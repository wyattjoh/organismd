//! organismd's own view of the Organism's bucket.

use std::time::Duration;

use anyhow::Context as _;
use futures::{StreamExt, TryStreamExt};
use object_store::aws::{AmazonS3, AmazonS3Builder, S3ConditionalPut};
use object_store::path::Path;
use object_store::{
    ObjectStore, ObjectStoreExt as _, PutMode, PutOptions, PutPayload, UpdateVersion,
};
use tokio_util::sync::CancellationToken;

use crate::config::{Config, Credentials};
use crate::lease;

/// S3's limit on keys per DeleteObjects request.
const DELETE_BATCH: usize = 1000;

#[derive(Clone)]
pub struct Bucket {
    store: AmazonS3,
    /// The Bucket lease's fence; every write through [`Bucket`] runs under it.
    fence: CancellationToken,
}

impl Bucket {
    pub fn new(config: &Config, credentials: &Credentials) -> anyhow::Result<Self> {
        Ok(Self {
            store: store(config, credentials)?,
            fence: CancellationToken::new(),
        })
    }

    /// The same bucket, with every write fenced by the Bucket lease.
    pub fn fenced(self, fence: CancellationToken) -> Self {
        Self { fence, ..self }
    }

    /// The object store behind the bucket, for the Bucket lease itself,
    /// whose writes are conditional rather than fenced.
    pub fn store(&self) -> &AmazonS3 {
        &self.store
    }

    /// The fence every write through this bucket runs under.
    pub fn fence(&self) -> &CancellationToken {
        &self.fence
    }

    pub async fn put(&self, key: &str, bytes: Vec<u8>) -> anyhow::Result<()> {
        lease::guard(&self.fence, async {
            self.store.put(&Path::from(key), bytes.into()).await?;
            Ok(())
        })
        .await
    }

    /// Deletes `key`; Ok when it is already gone.
    pub async fn delete(&self, key: &str) -> anyhow::Result<()> {
        lease::guard(&self.fence, async {
            self.store.delete(&Path::from(key)).await?;
            Ok(())
        })
        .await
    }

    /// Writes `bytes` at `path` only if it is still as `mode` expects, and
    /// returns the new object's version.
    pub async fn put_conditional(
        &self,
        path: &Path,
        bytes: Vec<u8>,
        mode: PutMode,
    ) -> anyhow::Result<UpdateVersion> {
        let options = PutOptions {
            mode,
            ..PutOptions::default()
        };
        lease::guard(&self.fence, async {
            let written = self
                .store
                .put_opts(path, PutPayload::from(bytes), options)
                .await?;
            Ok(written.into())
        })
        .await
    }

    /// The mode that replaces whatever is at `path` now: an update of the
    /// object there, or a create when there is none.
    pub async fn mode_for(&self, path: &Path) -> anyhow::Result<PutMode> {
        match self.store.head(path).await {
            Ok(meta) => Ok(PutMode::Update(UpdateVersion {
                e_tag: meta.e_tag,
                version: meta.version,
            })),
            Err(object_store::Error::NotFound { .. }) => Ok(PutMode::Create),
            Err(error) => Err(error.into()),
        }
    }

    /// The object at `path` and its version, or `None` when there is none.
    pub async fn get_versioned(
        &self,
        path: &Path,
    ) -> anyhow::Result<Option<(bytes::Bytes, UpdateVersion)>> {
        let result = match self.store.get(path).await {
            Ok(result) => result,
            Err(object_store::Error::NotFound { .. }) => return Ok(None),
            Err(error) => return Err(error.into()),
        };
        let version = UpdateVersion {
            e_tag: result.meta.e_tag.clone(),
            version: result.meta.version.clone(),
        };
        Ok(Some((result.bytes().await?, version)))
    }

    /// The object at `key`, or `None` when there is none.
    pub async fn get(&self, key: &str) -> anyhow::Result<Option<bytes::Bytes>> {
        self.get_path(&Path::from(key)).await
    }

    /// The object at `path`, or `None` when there is none.
    pub async fn get_path(&self, path: &Path) -> anyhow::Result<Option<bytes::Bytes>> {
        let stored = self.get_versioned(path).await?;
        Ok(stored.map(|(bytes, _)| bytes))
    }

    /// Reads an object of a caller-validated length. Check the GET metadata before
    /// buffering, then enforce the same bound on the actual streamed body.
    pub async fn get_exact(&self, key: &str, length: usize) -> anyhow::Result<Option<Vec<u8>>> {
        let result = match self.store.get(&Path::from(key)).await {
            Ok(result) => result,
            Err(object_store::Error::NotFound { .. }) => return Ok(None),
            // S3 errors may include a response body. Do not propagate one here.
            Err(_) => anyhow::bail!("object GET failed"),
        };
        if result.meta.size != length as u64 {
            anyhow::bail!("staged object size does not match {length} bytes");
        }
        let mut stream = result.into_stream();
        let mut body = Vec::with_capacity(length);
        while let Some(chunk) = stream.next().await {
            let chunk = chunk.map_err(|_| anyhow::anyhow!("read staged object stream failed"))?;
            if chunk.len() > length - body.len() {
                anyhow::bail!("staged object body exceeds {length} bytes");
            }
            body.extend_from_slice(&chunk);
        }
        if body.len() != length {
            anyhow::bail!("staged object body is shorter than {length} bytes");
        }
        Ok(Some(body))
    }

    /// The object at `path`, or `None` when there is none. One larger than
    /// `limit` is never buffered and reads as empty, which nothing decodes.
    pub async fn get_bounded(&self, path: &Path, limit: usize) -> anyhow::Result<Option<Vec<u8>>> {
        let result = match self.store.get(path).await {
            Ok(result) => result,
            Err(object_store::Error::NotFound { .. }) => return Ok(None),
            Err(error) => return Err(error.into()),
        };
        if result.meta.size > limit as u64 {
            return Ok(Some(Vec::new()));
        }
        let mut stream = result.into_stream();
        let mut body = Vec::new();
        while let Some(chunk) = stream.try_next().await? {
            if chunk.len() > limit - body.len() {
                return Ok(Some(Vec::new()));
            }
            body.extend_from_slice(&chunk);
        }
        Ok(Some(body))
    }

    /// The size of the object at `key`, or `None` when there is none.
    pub async fn size(&self, key: &str) -> anyhow::Result<Option<u64>> {
        self.size_path(&Path::from(key)).await
    }

    /// The size of the object at `path`, or `None` when there is none. Pass a
    /// listed location here as it is: [`Bucket::size`] would encode a `%` in
    /// it again, and so name another object.
    async fn size_path(&self, path: &Path) -> anyhow::Result<Option<u64>> {
        match self.store.head(path).await {
            Ok(meta) => Ok(Some(meta.size)),
            Err(object_store::Error::NotFound { .. }) => Ok(None),
            Err(error) => Err(error.into()),
        }
    }

    /// Whether the store has no such bucket, as for an App's own before its
    /// first launch.
    pub async fn missing(&self) -> anyhow::Result<bool> {
        match self.store.list(None).next().await {
            None | Some(Ok(_)) => Ok(false),
            // object_store reports a failed listing only as a generic error.
            Some(Err(error)) if format!("{error:?}").contains("<Code>NoSuchBucket</Code>") => {
                Ok(true)
            }
            Some(Err(error)) => Err(error.into()),
        }
    }

    /// The bytes of the objects under `prefix/`, summed as they are listed,
    /// so no more than a page of keys is held. A page that takes longer than
    /// `wait` fails the whole.
    pub async fn bytes_under(&self, prefix: &str, wait: Duration) -> anyhow::Result<u64> {
        let mut listed = self.store.list(Some(&Path::from(prefix)));
        let mut bytes = 0;
        loop {
            let next = tokio::time::timeout(wait, listed.next()).await;
            let next = next.with_context(|| format!("listing Prefix {prefix} stalled"))?;
            let Some(object) = next.transpose()? else {
                return Ok(bytes);
            };
            bytes += object.size;
        }
    }

    /// Deletes every object under `prefix/`, one batch at a time, each only
    /// while organismd still holds the lease. Listing is segment-based, so
    /// the Prefix `app` never matches keys of a sibling Prefix such as
    /// `app-2`.
    pub async fn delete_prefix(&self, prefix: &str) -> anyhow::Result<usize> {
        self.delete_under(Some(&Path::from(prefix))).await
    }

    /// Deletes every object in the bucket, as [`Bucket::delete_prefix`]
    /// does: only for a bucket of an App's own.
    pub async fn delete_all(&self) -> anyhow::Result<usize> {
        self.delete_under(None).await
    }

    /// Deletes every object under `prefix`, or in the whole bucket, as
    /// [`Bucket::delete_prefix`] does. Completion requires strongly consistent LIST and HEAD: an empty
    /// listing on a weakly consistent store cannot prove the Prefix is empty.
    /// Key ordering is immaterial. See ADR 0007.
    async fn delete_under(&self, prefix: Option<&Path>) -> anyhow::Result<usize> {
        let what = prefix.map_or_else(
            || "the bucket".to_string(),
            |prefix| format!("Prefix {prefix}"),
        );
        let mut deleted = 0;
        loop {
            // Start a fresh listing after each batch: a continuation token
            // from a listing whose preceding keys were deleted need not be
            // valid on every S3-compatible store. Never retain the entire
            // Prefix (or mistake a failed listing for an empty one).
            let locations: Vec<_> = self
                .store
                .list(prefix)
                .map_ok(|meta| meta.location)
                .take(DELETE_BATCH)
                .try_collect()
                .await?;
            if locations.is_empty() {
                return Ok(deleted);
            }
            // LIST need not be lexically ordered (SeaweedFS walks directories).
            // Prove progress instead: at least one key in this batch must exist
            // before deletion and be gone afterwards. A stale listing fails
            // rather than repeatedly deleting missing keys indefinitely, and
            // no history of the entire Prefix needs to be retained.
            let progress = locations[0].clone();
            anyhow::ensure!(
                self.size_path(&progress).await?.is_some(),
                "listing {what} did not advance after deletion: listed key {progress} is absent; retry cleanup"
            );
            let count = locations.len();
            let batch = futures::stream::iter(locations.into_iter().map(Ok)).boxed();
            lease::guard(&self.fence, async {
                self.store
                    .delete_stream(batch)
                    .try_collect::<Vec<_>>()
                    .await?;
                anyhow::ensure!(
                    self.size_path(&progress).await?.is_none(),
                    "deleting {what} did not remove key {progress}; retry cleanup"
                );
                Ok(())
            })
            .await?;
            deleted += count;
        }
    }
}

/// A client for the Organism's bucket holding `credentials`.
pub fn store(config: &Config, credentials: &Credentials) -> anyhow::Result<AmazonS3> {
    let mut builder = AmazonS3Builder::new()
        .with_bucket_name(&config.bucket)
        .with_region(&config.region)
        .with_access_key_id(&credentials.access_key_id)
        .with_secret_access_key(&credentials.secret_access_key)
        // The Registry's Bucket lease relies on If-Match writes, as
        // the Registry's other leases do.
        .with_conditional_put(S3ConditionalPut::ETagMatch);
    if let Some(token) = &credentials.session_token {
        builder = builder.with_token(token);
    }
    // Path-style against explicit S3-compatible endpoints, as the Supervisor's own bucket client does.
    if let Some(endpoint) = &config.endpoint {
        builder = builder
            .with_endpoint(endpoint)
            .with_allow_http(endpoint.starts_with("http://"))
            .with_virtual_hosted_style_request(false);
    }
    Ok(builder.build()?)
}

/// Whether a conditional write failed because its object changed under it.
pub fn lost_race(error: &anyhow::Error) -> bool {
    matches!(
        error.downcast_ref::<object_store::Error>(),
        Some(object_store::Error::Precondition { .. } | object_store::Error::AlreadyExists { .. })
    )
}

#[cfg(test)]
mod tests {
    use axum::http::StatusCode;

    use super::*;

    /// A bucket whose store answers every request with `status` and `body`.
    async fn answering(status: StatusCode, body: &'static str) -> Bucket {
        let router = axum::Router::new().fallback(move || async move { (status, body) });
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        tokio::spawn(axum::serve(listener, router).into_future());
        let config = Config::parse(&format!(
            r#"{{ "bucket": "own", "region": "auto", "endpoint": "http://{address}", "budget": {{ "memoryMb": 1024 }} }}"#
        ));
        let credentials = Credentials {
            access_key_id: "id".into(),
            secret_access_key: "secret".into(),
            session_token: None,
        };
        Bucket::new(&config.unwrap(), &credentials).unwrap()
    }

    #[tokio::test]
    async fn only_a_store_that_names_no_such_bucket_says_it_is_missing() {
        let missing = "<Error><Code>NoSuchBucket</Code><Message>none</Message></Error>";
        let bucket = answering(StatusCode::NOT_FOUND, missing).await;
        assert!(bucket.missing().await.unwrap());
        let empty = "<ListBucketResult><KeyCount>0</KeyCount><IsTruncated>false</IsTruncated></ListBucketResult>";
        let bucket = answering(StatusCode::OK, empty).await;
        assert!(!bucket.missing().await.unwrap());
        for (status, body) in [
            (StatusCode::NOT_FOUND, "not found"),
            (
                StatusCode::FORBIDDEN,
                "<Error><Code>AccessDenied</Code></Error>",
            ),
        ] {
            let bucket = answering(status, body).await;
            assert!(bucket.missing().await.is_err(), "{status}");
        }
    }
}
