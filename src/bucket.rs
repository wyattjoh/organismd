//! organismd's own view of the Organism's bucket.

use futures::{StreamExt, TryStreamExt};
use object_store::ObjectStore;
use object_store::aws::{AmazonS3, AmazonS3Builder};
use object_store::path::Path;

use crate::config::{Config, Credentials};

pub struct Bucket {
    store: AmazonS3,
}

impl Bucket {
    pub fn new(config: &Config, credentials: &Credentials) -> anyhow::Result<Self> {
        let mut builder = AmazonS3Builder::new()
            .with_bucket_name(&config.bucket)
            .with_region(&config.region)
            .with_access_key_id(&credentials.access_key_id)
            .with_secret_access_key(&credentials.secret_access_key);
        if let Some(token) = &credentials.session_token {
            builder = builder.with_token(token);
        }
        // Path-style against explicit S3-compatible endpoints, as celld does.
        if let Some(endpoint) = &config.endpoint {
            builder = builder
                .with_endpoint(endpoint)
                .with_allow_http(endpoint.starts_with("http://"))
                .with_virtual_hosted_style_request(false);
        }
        Ok(Self {
            store: builder.build()?,
        })
    }

    /// Deletes every object under `prefix/`. Listing is segment-based, so the
    /// Prefix `app` never matches keys of a sibling Prefix such as `app-2`.
    pub async fn delete_prefix(&self, prefix: &str) -> anyhow::Result<usize> {
        let locations = self
            .store
            .list(Some(&Path::from(prefix)))
            .map_ok(|meta| meta.location)
            .boxed();
        let deleted = self
            .store
            .delete_stream(locations)
            .try_collect::<Vec<_>>()
            .await?;
        Ok(deleted.len())
    }
}
