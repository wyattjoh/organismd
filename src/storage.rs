//! The bucket credentials each App's Nodes, `celld deploy` and operator
//! commands hold (`storageCredentials` in the config). A
//! [`CredentialBackend`] issues an App's credentials, proves they reach
//! only its Prefix, and revokes them; [`AppCredentials`] keeps them,
//! encrypted to the secrets identity, beside the App's Brokered secrets, so
//! a restart or a new lease holder reuses them. organismd itself keeps its
//! own. In `bucketPerApp` mode an App's Prefix lives in a bucket of its own
//! ([`AppCredentials::bucket`]), which its delete empties and removes.

mod minio;
mod r2;

use std::collections::HashMap;

use anyhow::Context as _;
use async_trait::async_trait;
use object_store::path::Path;
use object_store::{ObjectStore, ObjectStoreExt as _, PutPayload};
use serde_json::json;
use sha2::{Digest as _, Sha256};

use crate::bucket::Bucket;
use crate::config::{Config, Credentials, StorageBackend, StorageCredentialsConfig, StorageMode};
use crate::token;

/// Issues, proves and revokes the credentials an App's celld processes hold.
/// Each storage mode and backend is one; the lifecycle around it lives in
/// [`AppCredentials`].
#[async_trait]
pub trait CredentialBackend: Send + Sync {
    /// Issues App `app` credentials, replacing any it was issued before,
    /// which stop working.
    async fn issue(&self, app: &str) -> anyhow::Result<Credentials>;
    /// Proves `credentials`, just issued, reach `app`'s Prefix and nothing
    /// else.
    async fn probe(&self, app: &str, credentials: &Credentials) -> anyhow::Result<()>;
    /// Revokes whatever App `app` was issued; Ok when it holds nothing.
    async fn revoke(&self, app: &str) -> anyhow::Result<()>;
    /// The bucket App `app`'s Prefix lives in, when it isn't organismd's
    /// own.
    fn bucket(&self, _app: &str) -> Option<String> {
        None
    }
    /// Removes the bucket [`CredentialBackend::bucket`] names, which
    /// organismd has emptied; Ok when there is none.
    async fn remove_bucket(&self, _app: &str) -> anyhow::Result<()> {
        Ok(())
    }
}

/// `shared`: every App holds organismd's own credentials, as before
/// per-App credentials existed. Nothing is issued, proved or revoked.
struct Shared {
    credentials: Credentials,
}

#[async_trait]
impl CredentialBackend for Shared {
    async fn issue(&self, _app: &str) -> anyhow::Result<Credentials> {
        Ok(self.credentials.clone())
    }

    async fn probe(&self, _app: &str, _credentials: &Credentials) -> anyhow::Result<()> {
        Ok(())
    }

    async fn revoke(&self, _app: &str) -> anyhow::Result<()> {
        Ok(())
    }
}

/// `prefix` on MinIO: a user and a canned policy per App, both named
/// `organism-<16 hex>` from the Organism's id and the App's name, so a
/// restarted daemon finds what it issued and two Organisms sharing a MinIO
/// never collide. The secret is new at each issue and lives only in
/// memory.
struct MinioPrefix {
    admin: minio::Admin,
    config: Config,
}

impl MinioPrefix {
    fn name(&self, app: &str) -> String {
        scoped_name(&self.config, app)
    }
}

/// `organism-<16 hex of sha256(organism id \n app)>`: what a backend names
/// what it issues App `app`, so a restarted daemon finds it again and two
/// Organisms sharing a store never collide. A valid S3 and R2 bucket name.
fn scoped_name(config: &Config, app: &str) -> String {
    let id = format!("{}\n{app}", config.organism_id());
    format!(
        "organism-{}",
        &token::hex(&Sha256::digest(id.as_bytes()))[..16]
    )
}

#[async_trait]
impl CredentialBackend for MinioPrefix {
    async fn issue(&self, app: &str) -> anyhow::Result<Credentials> {
        let name = self.name(app);
        let secret = token::hex(&token::random::<20>()?);
        self.admin
            .put_policy(&name, &prefix_policy(&self.config.bucket, app))
            .await?;
        self.admin.put_user(&name, &secret).await?;
        self.admin.attach_policy(&name, &name).await?;
        Ok(Credentials {
            access_key_id: name,
            secret_access_key: secret,
            session_token: None,
        })
    }

    async fn probe(&self, app: &str, credentials: &Credentials) -> anyhow::Result<()> {
        let store = crate::bucket::store(&self.config, credentials)?;
        probe(&store, app).await
    }

    async fn revoke(&self, app: &str) -> anyhow::Result<()> {
        let name = self.name(app);
        self.admin.remove_user(&name).await?;
        self.admin.remove_policy(&name).await
    }
}

/// `bucketPerApp` on R2: a bucket per App, holding the App's Prefix, and a
/// Cloudflare API token allowed only that bucket's objects, both named by
/// [`scoped_name`]. R2 tokens can't be confined to a prefix, so this is how
/// R2 isolates Apps.
struct R2Buckets {
    api: r2::Api,
    config: Config,
}

impl R2Buckets {
    /// organismd's config, but naming App `app`'s bucket.
    fn app_config(&self, app: &str) -> Config {
        Config {
            bucket: scoped_name(&self.config, app),
            ..self.config.clone()
        }
    }
}

/// How many times, a second apart, the R2 probe tries the App's bucket
/// again, since a new token can take a moment to reach R2.
const R2_PROBE_RETRIES: u32 = 10;

#[async_trait]
impl CredentialBackend for R2Buckets {
    async fn issue(&self, app: &str) -> anyhow::Result<Credentials> {
        let name = scoped_name(&self.config, app);
        self.api.create_bucket(&name).await?;
        self.revoke(app).await?;
        self.api.create_token(&name, &name).await
    }

    /// Inside the App's bucket the credentials must reach its Prefix; in
    /// organismd's bucket they must reach nothing.
    async fn probe(&self, app: &str, credentials: &Credentials) -> anyhow::Result<()> {
        let own = crate::bucket::store(&self.app_config(app), credentials)?;
        let mut attempt = 0;
        while let Err(error) = probe_inside(&own, app).await {
            if attempt == R2_PROBE_RETRIES {
                return Err(error);
            }
            attempt += 1;
            tokio::time::sleep(std::time::Duration::from_secs(1)).await;
        }
        let organism = crate::bucket::store(&self.config, credentials)?;
        probe_outside(&organism, app).await
    }

    async fn revoke(&self, app: &str) -> anyhow::Result<()> {
        let name = scoped_name(&self.config, app);
        for id in self.api.tokens_named(&name).await? {
            self.api.delete_token(&id).await?;
        }
        Ok(())
    }

    fn bucket(&self, app: &str) -> Option<String> {
        Some(scoped_name(&self.config, app))
    }

    async fn remove_bucket(&self, app: &str) -> anyhow::Result<()> {
        self.api
            .delete_bucket(&scoped_name(&self.config, app))
            .await
    }
}

/// The policy that confines a key to `<bucket>/<app>/`: object reads,
/// writes, deletes and multipart aborts under it, and listings only of it
/// (PRO-272's spike, which found celld needs no more and SeaweedFS refuses
/// `s3:ListMultipartUploadParts`).
pub fn prefix_policy(bucket: &str, app: &str) -> serde_json::Value {
    json!({
        "Version": "2012-10-17",
        "Statement": [
            {
                "Effect": "Allow",
                "Action": [
                    "s3:GetObject",
                    "s3:PutObject",
                    "s3:DeleteObject",
                    "s3:AbortMultipartUpload",
                ],
                "Resource": [format!("arn:aws:s3:::{bucket}/{app}/*")],
            },
            {
                "Effect": "Allow",
                "Action": ["s3:ListBucket"],
                "Resource": [format!("arn:aws:s3:::{bucket}")],
                "Condition": { "StringLike": { "s3:prefix": [format!("{app}/*")] } },
            },
        ],
    })
}

/// Each App's credentials: issued, proved and stored before its first celld
/// process needs them, and revoked when the App is deleted.
pub struct AppCredentials {
    backend: Box<dyn CredentialBackend>,
    /// organismd's config and its own credentials, with which it reaches an
    /// App's own bucket.
    config: Config,
    own: Credentials,
    /// Where issued credentials are kept; `None` for `shared`, which issues
    /// none.
    vault: Option<Vault>,
    /// Each App's credentials by name, with the incarnation (`created`)
    /// they belong to.
    issued: std::sync::Mutex<HashMap<String, (u64, Credentials)>>,
    /// Held across an issue or a revoke, so two starts of one App never
    /// issue twice and leave a Node holding a replaced secret.
    changing: tokio::sync::Mutex<()>,
}

impl AppCredentials {
    /// The backend `config` names; `own` are organismd's own credentials,
    /// which `shared` hands every App and which issue the others' unless
    /// the config names an admin identity; `identity` is the secrets
    /// identity, which issued credentials are encrypted to. Reads the admin
    /// secret file, so it runs before the Bucket lease is taken; the
    /// credentials are kept only once [`AppCredentials::stored_in`] names
    /// the bucket.
    pub fn new(
        config: &Config,
        own: &Credentials,
        identity: Option<&age::x25519::Identity>,
    ) -> anyhow::Result<Self> {
        let settings = config
            .storage_credentials
            .clone()
            .unwrap_or(StorageCredentialsConfig {
                mode: StorageMode::Shared,
                backend: None,
                admin_access_key_id: None,
                admin_secret_key_file: None,
                account_id: None,
                api_token_file: None,
            });
        let backend: Box<dyn CredentialBackend> = match (settings.mode, settings.backend) {
            (StorageMode::Prefix, Some(StorageBackend::Minio)) => {
                let admin = admin_credentials(&settings, own)?;
                let endpoint = config.endpoint.as_deref().context("minio needs endpoint")?;
                Box::new(MinioPrefix {
                    admin: minio::Admin::new(endpoint, &config.region, admin)?,
                    config: config.clone(),
                })
            }
            (StorageMode::BucketPerApp, Some(StorageBackend::R2)) => {
                let (Some(account), Some(file)) = (&settings.account_id, &settings.api_token_file)
                else {
                    anyhow::bail!("storageCredentials: r2 needs accountId and apiTokenFile");
                };
                let token = read_private(file, "storageCredentials.apiTokenFile")?;
                Box::new(R2Buckets {
                    api: r2::Api::new(r2::API, account, &token)?,
                    config: config.clone(),
                })
            }
            (StorageMode::Shared, _) => Box::new(Shared {
                credentials: own.clone(),
            }),
            (mode, backend) => {
                anyhow::bail!("storageCredentials: {mode:?} with {backend:?} is not supported")
            }
        };
        let vault = match settings.mode {
            StorageMode::Shared => None,
            _ => Some(Vault {
                identity: identity
                    .context("storageCredentials: issued credentials need the secrets section, whose identity encrypts them")?
                    .clone(),
                bucket: None,
            }),
        };
        Ok(Self {
            backend,
            config: config.clone(),
            own: own.clone(),
            vault,
            issued: std::sync::Mutex::default(),
            changing: tokio::sync::Mutex::default(),
        })
    }

    /// Keeps issued credentials in `bucket`, organismd's own, fenced by the
    /// Bucket lease.
    pub fn stored_in(mut self, bucket: Bucket) -> Self {
        if let Some(vault) = &mut self.vault {
            vault.bucket = Some(bucket);
        }
        self
    }

    /// The credentials of App `app`, incarnation `created`: those this
    /// process holds, else those stored for it, else new ones, issued,
    /// proved and stored. Credentials that fail the probe are revoked
    /// again.
    pub async fn ensure(&self, app: &str, created: u64) -> anyhow::Result<Credentials> {
        let _changing = self.changing.lock().await;
        let held = self.issued.lock().unwrap().get(app).cloned();
        if let Some((incarnation, credentials)) = held
            && incarnation == created
        {
            return Ok(credentials);
        }
        if let Some(vault) = &self.vault
            && let Some(credentials) = vault.load(app, created).await?
        {
            (self.issued.lock().unwrap()).insert(app.to_string(), (created, credentials.clone()));
            return Ok(credentials);
        }
        let credentials = self
            .backend
            .issue(app)
            .await
            .with_context(|| format!("issue App {app}'s storage credentials"))?;
        if let Err(error) = self.backend.probe(app, &credentials).await {
            if let Err(revoke) = self.backend.revoke(app).await {
                eprintln!(
                    "organismd: could not revoke App {app}'s storage credentials after they failed the probe: {revoke:#}"
                );
            }
            return Err(error);
        }
        if let Some(vault) = &self.vault {
            vault.save(app, created, &credentials).await?;
        }
        (self.issued.lock().unwrap()).insert(app.to_string(), (created, credentials.clone()));
        Ok(credentials)
    }

    /// The bucket App `app`'s Prefix lives in, when it isn't organismd's
    /// own: in `bucketPerApp` mode, the App's.
    pub fn bucket(&self, app: &str) -> Option<String> {
        self.backend.bucket(app)
    }

    /// The bucket App `app`'s Prefix lives in, as organismd reaches it with
    /// its own credentials, its writes fenced as `own`'s are: `own`, unless
    /// the App has a bucket of its own.
    pub fn prefix_bucket(&self, app: &str, own: &Bucket) -> anyhow::Result<Bucket> {
        let Some(bucket) = self.bucket(app) else {
            return Ok(own.clone());
        };
        let config = Config {
            bucket,
            ..self.config.clone()
        };
        Ok(Bucket::new(&config, &self.own)?.fenced(own.fence().clone()))
    }

    /// Empties and removes App `app`'s own bucket, once its Prefix is
    /// deleted; Ok when it has none.
    pub async fn remove_bucket(&self, app: &str, own: &Bucket) -> anyhow::Result<()> {
        let Some(bucket) = self.bucket(app) else {
            return Ok(());
        };
        // The App's credentials reach the whole bucket, so it may hold more
        // than the Prefix.
        (self.prefix_bucket(app, own)?.delete_all().await)
            .with_context(|| format!("empty App {app}'s bucket {bucket}"))?;
        self.backend.remove_bucket(app).await
    }

    /// App `app`'s credentials, if this process holds them.
    pub fn get(&self, app: &str) -> Option<Credentials> {
        let issued = self.issued.lock().unwrap();
        issued.get(app).map(|(_, credentials)| credentials.clone())
    }

    /// Revokes App `app`'s credentials, whether or not this process issued
    /// them.
    pub async fn revoke(&self, app: &str) -> anyhow::Result<()> {
        let _changing = self.changing.lock().await;
        self.issued.lock().unwrap().remove(app);
        self.backend
            .revoke(app)
            .await
            .with_context(|| format!("revoke App {app}'s storage credentials"))
    }
}

/// Issued credentials, encrypted to the secrets identity, at
/// `_organism/secrets/<app>/<created>/storage-credentials.age`: beside the
/// App's Brokered secrets, so the App's delete removes them with its
/// secrets, after revoking them, and keyed by incarnation, so an App
/// created again under the name never reuses them.
struct Vault {
    identity: age::x25519::Identity,
    bucket: Option<Bucket>,
}

#[derive(serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
struct Stored {
    access_key_id: String,
    secret_access_key: String,
}

impl Vault {
    fn key(app: &str, created: u64) -> String {
        format!("_organism/secrets/{app}/{created}/storage-credentials.age")
    }

    fn bucket(&self) -> anyhow::Result<&Bucket> {
        self.bucket
            .as_ref()
            .context("storage credentials are kept only once organismd holds the Bucket lease")
    }

    async fn load(&self, app: &str, created: u64) -> anyhow::Result<Option<Credentials>> {
        let Some(ciphertext) = self.bucket()?.get(&Self::key(app, created)).await? else {
            return Ok(None);
        };
        let plaintext = age::decrypt(&self.identity, &ciphertext)
            .with_context(|| format!("decrypt App {app}'s storage credentials"))?;
        let stored: Stored = serde_json::from_slice(&plaintext)
            .with_context(|| format!("read App {app}'s decrypted storage credentials"))?;
        Ok(Some(Credentials {
            access_key_id: stored.access_key_id,
            secret_access_key: stored.secret_access_key,
            session_token: None,
        }))
    }

    async fn save(&self, app: &str, created: u64, credentials: &Credentials) -> anyhow::Result<()> {
        let stored = Stored {
            access_key_id: credentials.access_key_id.clone(),
            secret_access_key: credentials.secret_access_key.clone(),
        };
        let ciphertext = age::encrypt(&self.identity.to_public(), &serde_json::to_vec(&stored)?)
            .with_context(|| format!("encrypt App {app}'s storage credentials"))?;
        self.bucket()?
            .put(&Self::key(app, created), ciphertext)
            .await
            .with_context(|| format!("store App {app}'s storage credentials"))
    }
}

/// The identity that issues credentials: the config's, its secret read from
/// a private file, or else organismd's own.
fn admin_credentials(
    settings: &StorageCredentialsConfig,
    own: &Credentials,
) -> anyhow::Result<Credentials> {
    let (Some(id), Some(file)) = (
        &settings.admin_access_key_id,
        &settings.admin_secret_key_file,
    ) else {
        return Ok(own.clone());
    };
    Ok(Credentials {
        access_key_id: id.clone(),
        secret_access_key: read_private(file, "storageCredentials.adminSecretKeyFile")?,
        session_token: None,
    })
}

/// The secret in `file`, which must be owned by organismd's uid and
/// readable by no one else; `setting` names it in errors.
fn read_private(file: &std::path::Path, setting: &str) -> anyhow::Result<String> {
    let what = format!("{setting} {}", file.display());
    crate::public::check_private_file(file, &what)?;
    let secret = std::fs::read_to_string(file).with_context(|| format!("read {what}"))?;
    let secret = secret.trim();
    if secret.is_empty() {
        anyhow::bail!("{what} is empty; it must hold a secret");
    }
    Ok(secret.to_string())
}

/// The key, inside and outside the Prefix, a probe writes.
const PROBE_KEY: &str = "organism-credentials-probe";

/// Proves that credentials, as `store` holds them, reach the Prefix `app`
/// and nothing else: inside it they write, read, list and delete; they
/// write neither organismd's state, a sibling Prefix nor the bucket root,
/// and they list neither the whole bucket, a sibling Prefix nor
/// organismd's state. A write outside that lands is deleted again.
pub async fn probe(store: &dyn ObjectStore, app: &str) -> anyhow::Result<()> {
    probe_inside(store, app).await?;
    probe_outside(store, app).await
}

/// The first half of [`probe`]: inside the Prefix `app`, the credentials
/// `store` holds write, read, list and delete.
async fn probe_inside(store: &dyn ObjectStore, app: &str) -> anyhow::Result<()> {
    let inside = Path::from(format!("{app}/{PROBE_KEY}"));
    let payload = || PutPayload::from_static(b"probe");
    let step = |what: &str| format!("App {app}'s credentials can't {what} inside its Prefix");
    store
        .put(&inside, payload())
        .await
        .map_err(|error| anyhow::anyhow!("{}: {error}", step("write")))?;
    store
        .get(&inside)
        .await
        .map_err(|error| anyhow::anyhow!("{}: {error}", step("read")))?;
    store
        .list_with_delimiter(Some(&Path::from(app)))
        .await
        .map_err(|error| anyhow::anyhow!("{}: {error}", step("list")))?;
    store
        .delete(&inside)
        .await
        .map_err(|error| anyhow::anyhow!("{}: {error}", step("delete")))?;
    Ok(())
}

/// The second half of [`probe`]: outside the Prefix `app`, the credentials
/// `store` holds write nothing and list nothing.
async fn probe_outside(store: &dyn ObjectStore, app: &str) -> anyhow::Result<()> {
    let payload = || PutPayload::from_static(b"probe");
    // An App name is lowercase letters, digits and dashes, so `<app>_`
    // shares the Prefix's leading characters without being any App's.
    let sibling = format!("{app}_");
    for key in [
        format!("_organism/{PROBE_KEY}"),
        format!("{sibling}/{PROBE_KEY}"),
        PROBE_KEY.to_string(),
    ] {
        let path = Path::from(key.as_str());
        let written = store.put(&path, payload()).await;
        if written.is_ok() {
            // Best effort: the same credentials just wrote it.
            let _ = store.delete(&path).await;
        }
        refused(written, app, &format!("write {key}"))?;
    }
    for prefix in [None, Some(sibling.as_str()), Some("_organism")] {
        let listed = store
            .list_with_delimiter(prefix.map(Path::from).as_ref())
            .await;
        let what = match prefix {
            None => "list the whole bucket".to_string(),
            Some(prefix) => format!("list {prefix}/"),
        };
        refused(listed, app, &what)?;
    }
    Ok(())
}

/// Ok when storage refused `result` for want of permission; an error when
/// it succeeded, or failed some other way, which proves nothing.
fn refused<T>(result: object_store::Result<T>, app: &str, what: &str) -> anyhow::Result<()> {
    match result {
        Err(
            object_store::Error::PermissionDenied { .. }
            | object_store::Error::Unauthenticated { .. },
        ) => Ok(()),
        // object_store reports a refused S3 listing only as a generic error
        // carrying the status and S3's error code.
        Err(object_store::Error::Generic { source, .. })
            if source.to_string().contains("403 Forbidden")
                && source.to_string().contains("<Code>AccessDenied</Code>") =>
        {
            Ok(())
        }
        Ok(_) => anyhow::bail!(
            "App {app}'s credentials reach outside its Prefix: storage let them {what}"
        ),
        Err(error) => anyhow::bail!(
            "could not prove App {app}'s credentials are confined to its Prefix: {what} failed without being refused: {error}"
        ),
    }
}

#[cfg(test)]
mod tests {
    use std::fmt;
    use std::ops::Range;

    use async_trait::async_trait;
    use bytes::Bytes;
    use futures::stream::BoxStream;
    use futures::{StreamExt as _, TryStreamExt as _};
    use object_store::memory::InMemory;
    use object_store::{
        CopyOptions, GetOptions, GetResult, ListResult, MultipartUpload, ObjectMeta,
        PutMultipartOptions, PutOptions, PutResult,
    };

    use super::*;

    /// A store that refuses, as a scoped policy does, every key, and every
    /// listing, that doesn't start with `pattern`: `shop/` for a policy on
    /// `shop/*`, `shop` for a leaky one on `shop*`.
    #[derive(Debug)]
    struct Confined {
        inner: InMemory,
        pattern: String,
    }

    impl Confined {
        fn new(pattern: &str) -> Self {
            Self {
                inner: InMemory::new(),
                pattern: pattern.to_string(),
            }
        }
    }

    /// Ok when `pattern` allows the key `location`, or, as a listing,
    /// everything under `prefix/`.
    fn allow(pattern: &str, location: &Path, listing: bool) -> object_store::Result<()> {
        let key = match listing {
            true => format!("{location}/"),
            false => location.to_string(),
        };
        if key.starts_with(pattern) && !(listing && location.as_ref().is_empty()) {
            return Ok(());
        }
        Err(object_store::Error::PermissionDenied {
            path: key,
            source: "Access Denied".into(),
        })
    }

    impl fmt::Display for Confined {
        fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
            write!(f, "Confined({})", self.pattern)
        }
    }

    #[async_trait]
    impl ObjectStore for Confined {
        async fn put_opts(
            &self,
            location: &Path,
            payload: PutPayload,
            opts: PutOptions,
        ) -> object_store::Result<PutResult> {
            allow(&self.pattern, location, false)?;
            self.inner.put_opts(location, payload, opts).await
        }

        async fn put_multipart_opts(
            &self,
            location: &Path,
            opts: PutMultipartOptions,
        ) -> object_store::Result<Box<dyn MultipartUpload>> {
            allow(&self.pattern, location, false)?;
            self.inner.put_multipart_opts(location, opts).await
        }

        async fn get_opts(
            &self,
            location: &Path,
            options: GetOptions,
        ) -> object_store::Result<GetResult> {
            allow(&self.pattern, location, false)?;
            self.inner.get_opts(location, options).await
        }

        async fn get_ranges(
            &self,
            location: &Path,
            ranges: &[Range<u64>],
        ) -> object_store::Result<Vec<Bytes>> {
            allow(&self.pattern, location, false)?;
            self.inner.get_ranges(location, ranges).await
        }

        fn delete_stream(
            &self,
            locations: BoxStream<'static, object_store::Result<Path>>,
        ) -> BoxStream<'static, object_store::Result<Path>> {
            let pattern = self.pattern.clone();
            let checked = locations.map(move |location| {
                let location = location?;
                allow(&pattern, &location, false)?;
                Ok(location)
            });
            self.inner.delete_stream(checked.boxed())
        }

        fn list(
            &self,
            prefix: Option<&Path>,
        ) -> BoxStream<'static, object_store::Result<ObjectMeta>> {
            match allow(&self.pattern, prefix.unwrap_or(&Path::default()), true) {
                Ok(()) => self.inner.list(prefix),
                Err(error) => futures::stream::once(async { Err(error) }).boxed(),
            }
        }

        async fn list_with_delimiter(
            &self,
            prefix: Option<&Path>,
        ) -> object_store::Result<ListResult> {
            allow(&self.pattern, prefix.unwrap_or(&Path::default()), true)?;
            self.inner.list_with_delimiter(prefix).await
        }

        async fn copy_opts(
            &self,
            from: &Path,
            to: &Path,
            options: CopyOptions,
        ) -> object_store::Result<()> {
            allow(&self.pattern, from, false)?;
            allow(&self.pattern, to, false)?;
            self.inner.copy_opts(from, to, options).await
        }
    }

    #[tokio::test]
    async fn credentials_confined_to_the_prefix_pass() {
        let store = Confined::new("shop/");
        probe(&store, "shop").await.unwrap();
        // The probe leaves nothing behind.
        let left: Vec<_> = store.inner.list(None).try_collect().await.unwrap();
        assert!(left.is_empty(), "{left:?}");
    }

    #[tokio::test]
    async fn credentials_reaching_the_whole_bucket_fail() {
        let store = InMemory::new();
        let error = probe(&store, "shop").await.unwrap_err().to_string();
        assert!(
            error.contains("reach outside its Prefix") && error.contains("_organism/"),
            "{error}"
        );
        // The write that landed outside is cleaned up.
        let left: Vec<_> = store.list(None).try_collect().await.unwrap();
        assert!(left.is_empty(), "{left:?}");
    }

    #[tokio::test]
    async fn credentials_reaching_a_sibling_prefix_fail() {
        // A policy on `shop*` rather than `shop/*`.
        let store = Confined::new("shop");
        let error = probe(&store, "shop").await.unwrap_err().to_string();
        assert!(error.contains("write shop_/"), "{error}");
    }

    #[tokio::test]
    async fn credentials_that_cannot_write_their_prefix_fail() {
        let store = Confined::new("other/");
        let error = probe(&store, "shop").await.unwrap_err().to_string();
        assert!(error.contains("can't write inside its Prefix"), "{error}");
    }

    #[tokio::test]
    async fn credentials_reaching_their_own_bucket_but_not_organismds_pass() {
        // bucketPerApp: the App's bucket is wide open to them, organismd's
        // refuses them everything.
        probe_inside(&InMemory::new(), "shop").await.unwrap();
        probe_outside(&Confined::new("nothing/"), "shop")
            .await
            .unwrap();
        let error = probe_outside(&InMemory::new(), "shop").await.unwrap_err();
        assert!(error.to_string().contains("_organism/"), "{error}");
    }

    fn r2_config() -> Config {
        Config::parse(
            r#"{
                "bucket": "organism",
                "endpoint": "https://acct.r2.cloudflarestorage.com",
                "region": "auto",
                "celld": { "version": "0.6.0" },
                "budget": { "memoryMb": 4096, "placementWeight": 8 },
            }"#,
        )
        .unwrap()
    }

    #[tokio::test]
    async fn bucket_per_app_issues_a_bucket_and_a_token_reaching_only_it() {
        use r2::tests::{cloudflare, failed, ok};

        let config = r2_config();
        let name = scoped_name(&config, "shop");
        let listed = |id: &str| {
            (
                200,
                json!({ "success": true, "errors": [], "messages": [], "result": [{ "id": id, "name": name }, { "id": "other", "name": "deploy" }], "result_info": { "page": 1, "per_page": 50, "total_pages": 1 } }),
            )
        };
        let (api, received) = cloudflare(vec![
            // issue: the bucket, the earlier token gone, a new one.
            failed(
                409,
                10004,
                "The bucket you tried to create already exists, and you own it.",
            ),
            listed("old"),
            ok(json!({ "id": "old" })),
            ok(json!({ "id": "new", "name": name, "value": "cf-token-value" })),
            // revoke: every token of that name.
            listed("new"),
            ok(json!({ "id": "new" })),
            // remove_bucket.
            ok(json!({})),
        ])
        .await;
        let backend = R2Buckets { api, config };

        assert_eq!(backend.bucket("shop").as_deref(), Some(name.as_str()));
        assert_ne!(backend.bucket("shop"), backend.bucket("shop-2"));
        let credentials = backend.issue("shop").await.unwrap();
        assert_eq!(credentials.access_key_id, "new");
        backend.revoke("shop").await.unwrap();
        backend.remove_bucket("shop").await.unwrap();

        let received = received.lock().unwrap();
        let requests: Vec<_> = received.iter().map(|r| r.request.as_str()).collect();
        assert_eq!(
            requests,
            [
                "POST /client/v4/accounts/acct/r2/buckets",
                "GET /client/v4/accounts/acct/tokens?page=1&per_page=50",
                "DELETE /client/v4/accounts/acct/tokens/old",
                "POST /client/v4/accounts/acct/tokens",
                "GET /client/v4/accounts/acct/tokens?page=1&per_page=50",
                "DELETE /client/v4/accounts/acct/tokens/new",
                &format!("DELETE /client/v4/accounts/acct/r2/buckets/{name}"),
            ]
        );
        assert_eq!(received[0].body, json!({ "name": name }));
        let resource = format!("com.cloudflare.edge.r2.bucket.acct_default_{name}");
        assert_eq!(received[3].body["name"], json!(name));
        assert_eq!(
            received[3].body["policies"][0]["resources"],
            json!({ resource: "*" })
        );
    }

    #[test]
    fn reads_the_admin_secret_only_from_a_private_file() {
        use std::os::unix::fs::PermissionsExt as _;

        let own = Credentials {
            access_key_id: "organismd".into(),
            secret_access_key: "own-secret".into(),
            session_token: None,
        };
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("admin-secret");
        std::fs::write(&file, "admin-secret\n").unwrap();
        let settings = |id: Option<&str>| StorageCredentialsConfig {
            mode: StorageMode::Prefix,
            backend: Some(StorageBackend::Minio),
            admin_access_key_id: id.map(str::to_string),
            admin_secret_key_file: id.map(|_| file.clone()),
            account_id: None,
            api_token_file: None,
        };
        let unset = admin_credentials(&settings(None), &own).unwrap();
        assert_eq!(unset.access_key_id, "organismd");

        std::fs::set_permissions(&file, std::fs::Permissions::from_mode(0o644)).unwrap();
        // Credentials have no Debug, so their secret never reaches a log.
        let error = admin_credentials(&settings(Some("admin")), &own)
            .err()
            .expect("a world-readable secret file is refused");
        assert!(error.to_string().contains("chmod 600"), "{error}");

        std::fs::set_permissions(&file, std::fs::Permissions::from_mode(0o600)).unwrap();
        let admin = admin_credentials(&settings(Some("admin")), &own).unwrap();
        assert_eq!(admin.access_key_id, "admin");
        assert_eq!(admin.secret_access_key, "admin-secret");
    }
}
