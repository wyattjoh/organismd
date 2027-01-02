//! The bucket credentials each App's Instances and operator
//! commands hold (`storageCredentials` in the config). A
//! [`CredentialBackend`] issues an App's credentials, proves they reach
//! only its Prefix, and revokes them; [`AppCredentials`] keeps them,
//! encrypted to the secrets identity, beside the App's Brokered secrets, so
//! a restart or a new lease holder reuses them. organismd itself keeps its
//! own. In `bucketPerApp` mode an App's Prefix lives in a bucket of its own
//! ([`AppCredentials::bucket`]), which its delete empties and removes.

mod aws;
pub mod endpoint;
mod minio;
mod r2;
mod seaweedfs;

use std::collections::{HashMap, HashSet};
use std::sync::Arc;
use std::time::Duration;

use anyhow::Context as _;
use async_trait::async_trait;
use futures::TryStreamExt as _;
use object_store::path::Path;
use object_store::{ObjectStore, ObjectStoreExt as _, PutPayload};
use serde_json::json;
use sha2::{Digest as _, Sha256};

use crate::bucket::Bucket;
use crate::config::{Config, Credentials, StorageBackend, StorageCredentialsConfig, StorageMode};
use crate::secrets::Sealer;
use crate::token;

/// What status says of a rotation's new key that is still live and unused.
const UNUSED_KEY: &str = "an unused new storage key is still live until it is revoked";

/// Issues, proves and revokes the credentials an App's workerd processes hold.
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
    /// Issues App `app` credentials beside `current`, which keep working
    /// until [`CredentialBackend::revoke_key`] revokes them, so its Instances
    /// can Roll from one to the other.
    async fn rotate(&self, _app: &str, _current: &Credentials) -> anyhow::Result<Credentials> {
        anyhow::bail!("this store can't rotate an App's storage credentials")
    }
    /// Revokes only `credentials`, one of those App `app` was issued,
    /// leaving the others working; Ok when they are already gone.
    async fn revoke_key(&self, _app: &str, _credentials: &Credentials) -> anyhow::Result<()> {
        anyhow::bail!("this store can't revoke one of an App's storage credentials")
    }
    /// How often, and how far apart, a delete tries a revoked key before it
    /// gives up until its next retry: for as long as the store may go on
    /// honouring one.
    fn revocation(&self) -> Retry {
        Retry {
            attempts: 10,
            interval: Duration::from_millis(500),
        }
    }
    /// Whether [`CredentialBackend::rotate`] and
    /// [`CredentialBackend::revoke_key`] work.
    fn rotates(&self) -> bool {
        false
    }
    /// The store that issues, as an error names it, such as `MinIO at
    /// http://127.0.0.1:9000`.
    fn store(&self) -> String;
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

    fn store(&self) -> String {
        "organismd's own bucket credentials".to_string()
    }
}

/// The name of what a backend issues App `app`: `organism-<16 hex>` from
/// the Organism's id and the App's name, so a restarted daemon finds it
/// again and two Organisms sharing a store never collide. A valid S3 and
/// R2 bucket name.
fn issued_name(config: &Config, app: &str) -> String {
    let id = format!("{}\n{app}", config.organism_id());
    format!(
        "organism-{}",
        &token::hex(&Sha256::digest(id.as_bytes()))[..16]
    )
}

/// How often, and how far apart, a probe of new credentials is tried
/// before they count as failed, for a store that honours a new key only
/// after a moment, or a revoked one for a moment more.
#[derive(Clone, Copy)]
pub struct Retry {
    attempts: u32,
    interval: Duration,
}

impl Retry {
    /// `probe`'s result, tried until it succeeds or the attempts run out.
    async fn probe<F>(self, mut probe: impl FnMut() -> F) -> anyhow::Result<()>
    where
        F: Future<Output = anyhow::Result<()>>,
    {
        let mut attempt = 1;
        loop {
            match probe().await {
                Err(_) if attempt < self.attempts => {
                    attempt += 1;
                    tokio::time::sleep(self.interval).await;
                }
                result => return result,
            }
        }
    }

    /// Ok once `refused` is, [`REFUSALS`] times in a row; its last error when
    /// the attempts run out first.
    async fn refused<F>(self, mut refused: impl FnMut() -> F) -> anyhow::Result<()>
    where
        F: Future<Output = anyhow::Result<()>>,
    {
        let mut refusals = 0;
        let mut accepted = anyhow::anyhow!("not refused often enough");
        for attempt in 0..self.attempts {
            if attempt > 0 {
                tokio::time::sleep(self.interval).await;
            }
            match refused().await {
                Ok(()) => refusals += 1,
                Err(error) => (refusals, accepted) = (0, error),
            }
            if refusals == REFUSALS {
                return Ok(());
            }
        }
        Err(accepted)
    }
}

/// How many refusals in a row prove a revoked key dead: a store that
/// spreads the revocation over many servers may answer from one that has
/// heard of it, and then from one that hasn't.
const REFUSALS: u32 = 3;

/// The policy that confines a key to `<bucket>/<app>/`: object reads,
/// writes, deletes and multipart aborts under it, and listings only of it
/// (PRO-272's spike, which found workerd needs no more and SeaweedFS refuses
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

/// Where an App's storage credentials stand, as status reports them; never
/// the credentials themselves.
#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub enum CredentialState {
    /// `shared` mode: the App holds organismd's own.
    Shared,
    /// Not issued yet: the App's Instance hasn't needed them.
    Pending,
    /// Issued, proved and held.
    Issued,
    /// Being revoked as the App is deleted, retried until the store agrees.
    Revoking,
    /// Issuing them failed; for an App left on organismd's own during a
    /// switch from `shared`, until it is rotated or organismd next starts.
    Error,
}

/// An App's storage credentials in its view: their state and the last
/// error.
#[derive(Clone, Debug, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct CredentialView {
    pub state: CredentialState,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

/// The storage credential mode and backend, as status reports them.
#[derive(Clone, Copy, Debug, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct StorageView {
    pub mode: StorageMode,
    pub backend: Option<StorageBackend>,
}

/// The name a startup check issues its throwaway credentials under: no
/// App's, since an App name holds only lowercase letters, digits and
/// dashes.
const CHECK_APP: &str = "organism.startup-check";

/// Each App's credentials: issued, proved and stored before its first workerd
/// process needs them, and revoked when the App is deleted.
pub struct AppCredentials {
    backend: Box<dyn CredentialBackend>,
    /// The mode and backend in force, for status.
    view: StorageView,
    /// organismd's config and its own credentials, with which it reaches an
    /// App's own bucket.
    config: Config,
    /// organismd's own, which an App switched from `shared` keeps when its
    /// new credentials fail ([`AppCredentials::migrate`]).
    own: Credentials,
    /// Where issued credentials are kept; `None` for `shared`, which issues
    /// none.
    vault: Option<Vault>,
    /// Each App's credentials by name, with the incarnation (`created`)
    /// they belong to.
    issued: std::sync::Mutex<HashMap<String, (u64, Credentials)>>,
    /// Why issuing or revoking each App's credentials last failed, until
    /// it next succeeds.
    errors: std::sync::Mutex<HashMap<String, StatusError>>,
    /// The Apps whose credentials are being revoked.
    revoking: std::sync::Mutex<HashSet<String>>,
    /// Held across an issue, a rotation or a revoke, so two starts of one
    /// App never issue twice and leave an Instance holding a replaced secret.
    changing: tokio::sync::Mutex<()>,
}

impl AppCredentials {
    /// The backend `config` names; `own` are organismd's own credentials,
    /// which `shared` hands every App and which issue the others' unless
    /// the config names an admin identity; `identity` is the secrets
    /// identity, which issued credentials are encrypted to, and which
    /// `Config::validate` ensures every mode but `shared` has. Reads the
    /// admin secret file, so it runs before the Bucket lease is taken; the
    /// credentials are kept only once [`AppCredentials::stored_in`] names
    /// the bucket.
    pub fn new(
        config: &Config,
        own: &Credentials,
        sealer: Option<&Sealer>,
    ) -> anyhow::Result<Self> {
        let settings = config.storage();
        // `Config::validate` refuses every other pairing.
        let backend: Box<dyn CredentialBackend> = match (settings.mode, settings.backend) {
            (StorageMode::Shared, _) => Box::new(Shared {
                credentials: own.clone(),
            }),
            (_, Some(StorageBackend::Minio)) => Box::new(minio::Prefix::new(
                config,
                admin_credentials(&settings, own)?,
            )?),
            (_, Some(StorageBackend::Aws)) => Box::new(aws::Prefix::new(
                aws::ENDPOINT,
                admin_credentials(&settings, own)?,
                config.clone(),
            )?),
            (_, Some(StorageBackend::Seaweedfs)) => Box::new(seaweedfs::Prefix::new(
                config,
                admin_credentials(&settings, own)?,
            )?),
            (_, Some(StorageBackend::R2)) => {
                let (Some(account), Some(file)) = (&settings.account_id, &settings.api_token_file)
                else {
                    unreachable!("Config::validate refuses r2 without accountId and apiTokenFile")
                };
                let token = read_private(file, "storageCredentials.apiTokenFile")?;
                Box::new(r2::Buckets::new(
                    r2::Api::new(
                        settings.api_url.as_deref().unwrap_or(r2::API),
                        account,
                        &token,
                    )?,
                    config.clone(),
                    own.clone(),
                ))
            }
            (mode, None) => unreachable!("Config::validate refuses {mode:?} without a backend"),
        };
        let vault = match settings.mode {
            StorageMode::Shared => None,
            _ => Some(Vault {
                sealer: sealer
                    .expect(
                        "Config::validate refuses issued credentials without the secrets section",
                    )
                    .clone(),
                bucket: None,
            }),
        };
        Ok(Self {
            backend,
            view: StorageView {
                mode: settings.mode,
                backend: settings.backend,
            },
            config: config.clone(),
            own: own.clone(),
            vault,
            issued: std::sync::Mutex::default(),
            errors: std::sync::Mutex::default(),
            revoking: std::sync::Mutex::default(),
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

    /// Proves, as organismd starts, that the admin identity can issue
    /// credentials that reach only their Prefix and revoke them again: it
    /// issues, probes and revokes throwaway ones, under a name no App can
    /// have. The error names the store and the step that failed.
    pub async fn check(&self) -> anyhow::Result<()> {
        if self.vault.is_none() {
            return Ok(());
        }
        let store = self.backend.store();
        let failed = |step: &str| {
            format!(
                "storageCredentials: the startup check failed to {step} throwaway storage credentials on {store}, so Apps can't be given credentials of their own; check the admin identity's permissions"
            )
        };
        let credentials = (self.backend.issue(CHECK_APP).await).with_context(|| failed("issue"))?;
        let probed =
            (self.backend.probe(CHECK_APP, &credentials).await).with_context(|| failed("probe"));
        let revoked = (self.backend.revoke(CHECK_APP).await).with_context(|| failed("revoke"));
        let removed = (self.backend.remove_bucket(CHECK_APP).await)
            .with_context(|| failed("remove the bucket of"));
        probed.and(revoked).and(removed)
    }

    /// The credentials of App `app`, incarnation `created`: those this
    /// process holds, else those stored for it, else new ones, issued,
    /// proved and stored. Credentials that fail the probe are revoked
    /// again.
    pub async fn ensure(&self, app: &str, created: u64) -> anyhow::Result<Credentials> {
        let _changing = self.changing.lock().await;
        self.ensured(app, created).await
    }

    /// [`Self::ensure`], under the `changing` lock.
    async fn ensured(&self, app: &str, created: u64) -> anyhow::Result<Credentials> {
        let ensured = match self.kept(app, created).await {
            Ok(Some(credentials)) => return Ok(credentials),
            Ok(None) => self.issue(app, created).await,
            Err(error) => Err(error),
        };
        if let Err(error) = &ensured {
            self.failed(app, format!("{error:#}"));
        }
        ensured
    }

    /// [`Self::ensure`] for App `app`, incarnation `created`, restored from
    /// the Registry. One without stored credentials ran on organismd's own
    /// before `shared` was switched off; should its new ones fail, it keeps
    /// organismd's own until it is rotated or organismd next starts, status
    /// reports it as `error`, and the error says why. Stored credentials
    /// that can't be read are left to `ensure`, which fails the same way.
    pub async fn migrate(&self, app: &str, created: u64) -> Option<anyhow::Error> {
        let _changing = self.changing.lock().await;
        if !matches!(self.kept(app, created).await, Ok(None)) {
            return None;
        }
        let error = self.issue(app, created).await.err()?;
        (self.issued.lock().unwrap()).insert(app.to_string(), (created, self.own.clone()));
        self.failed(
            app,
            format!("stays on organismd's own storage credentials: {error:#}"),
        );
        Some(error)
    }

    /// The credentials of App `app`, incarnation `created`, that this
    /// process holds or that are stored for it.
    async fn kept(&self, app: &str, created: u64) -> anyhow::Result<Option<Credentials>> {
        let held = self.issued.lock().unwrap().get(app).cloned();
        if let Some((incarnation, credentials)) = held
            && incarnation == created
        {
            return Ok(Some(credentials));
        }
        let Some(vault) = &self.vault else {
            return Ok(None);
        };
        let stored = vault.load(app, created).await?;
        if let Some(credentials) = &stored {
            self.held(app, created, credentials.clone());
        }
        Ok(stored)
    }

    /// Issues App `app` new credentials, proves and stores them; revokes
    /// them again when they fail the probe.
    async fn issue(&self, app: &str, created: u64) -> anyhow::Result<Credentials> {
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
            vault.save(app, created, &credentials, Vec::new()).await?;
        }
        self.held(app, created, credentials.clone());
        Ok(credentials)
    }

    /// Holds `credentials` as App `app`'s, which clears its last error.
    fn held(&self, app: &str, created: u64, credentials: Credentials) {
        (self.issued.lock().unwrap()).insert(app.to_string(), (created, credentials));
        self.errors.lock().unwrap().remove(app);
    }

    /// Clears only the unused-key status error, never another
    /// one, such as a `migrate` fallback.
    fn unused_key_revoked(&self, app: &str) {
        let mut errors = self.errors.lock().unwrap();
        if errors.get(app).is_some_and(|error| error.unused_key) {
            errors.remove(app);
        }
    }

    fn failed(&self, app: &str, error: String) {
        let error = StatusError {
            unused_key: false,
            message: error,
        };
        self.errors.lock().unwrap().insert(app.to_string(), error);
    }

    /// Records that App `app`'s unused new key could not be revoked and is
    /// still live, until [`Self::unused_key_revoked`].
    fn failed_unused_key(&self, app: &str, revoke: &anyhow::Error) {
        let message = format!("{UNUSED_KEY}: {revoke:#}");
        let error = StatusError {
            unused_key: true,
            message,
        };
        self.errors.lock().unwrap().insert(app.to_string(), error);
    }

    /// Revokes the new key of a rotation of App `app` that left `old` as its
    /// credentials: organismd's own, which the App never lost, take the whole
    /// scoped key away.
    async fn revoke_new(
        &self,
        app: &str,
        old: &Credentials,
        new: &Credentials,
    ) -> anyhow::Result<()> {
        match self.is_own(old) {
            true => self.backend.revoke(app).await,
            false => self.backend.revoke_key(app, new).await,
        }
    }

    /// Whether `credentials` are organismd's own, as an App left on them by
    /// [`Self::migrate`] holds.
    fn is_own(&self, credentials: &Credentials) -> bool {
        credentials.access_key_id == self.own.access_key_id
    }

    /// The storage credential mode and backend in force.
    pub fn view(&self) -> StorageView {
        self.view
    }

    /// Where App `app`'s credentials stand, and why they last failed.
    pub fn app_view(&self, app: &str) -> CredentialView {
        let error = self
            .errors
            .lock()
            .unwrap()
            .get(app)
            .map(|error| error.message.clone());
        let state = if self.vault.is_none() {
            CredentialState::Shared
        } else if self.revoking.lock().unwrap().contains(app) {
            CredentialState::Revoking
        } else if error.is_some() {
            CredentialState::Error
        } else if self.issued.lock().unwrap().contains_key(app) {
            CredentialState::Issued
        } else {
            CredentialState::Pending
        };
        CredentialView { state, error }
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

    /// Deletes App `app`'s Prefix. A bucket of its own that is gone took the
    /// Prefix with it; organismd's own, missing, is an error.
    pub async fn delete_prefix(&self, app: &str, own: &Bucket) -> anyhow::Result<()> {
        let bucket = self.prefix_bucket(app, own)?;
        if self.bucket(app).is_some() && bucket.missing().await? {
            return Ok(());
        }
        bucket.delete_prefix(app).await.map(drop)
    }

    /// Empties and removes App `app`'s own bucket, once its Prefix is
    /// deleted; Ok when it has none, or when it is gone already.
    pub async fn remove_bucket(&self, app: &str, own: &Bucket) -> anyhow::Result<()> {
        let Some(bucket) = self.bucket(app) else {
            return Ok(());
        };
        // The App's credentials reach the whole bucket, so it may hold more
        // than the Prefix.
        let emptied = async {
            let app_bucket = self.prefix_bucket(app, own)?;
            if !app_bucket.missing().await? {
                app_bucket.delete_all().await?;
            }
            anyhow::Ok(())
        };
        (emptied.await).with_context(|| format!("empty App {app}'s bucket {bucket}"))?;
        // Cloudflare refuses to delete one that the store only failed to see
        // and that still holds objects.
        self.backend.remove_bucket(app).await
    }

    /// App `app`'s credentials, if this process holds them.
    pub fn get(&self, app: &str) -> Option<Credentials> {
        let issued = self.issued.lock().unwrap();
        issued.get(app).map(|(_, credentials)| credentials.clone())
    }

    /// Revokes App `app`'s credentials, whether or not this process issued
    /// them. Status reports them `revoking` until a revoke succeeds.
    pub async fn revoke(&self, app: &str) -> anyhow::Result<()> {
        let _changing = self.changing.lock().await;
        let revoked = self.revoked(app).await;
        self.settle_revoke(app, revoked)
    }

    /// [`Self::revoke`], under the `changing` lock, leaving the App
    /// `revoking` for [`Self::settle_revoke`].
    async fn revoked(&self, app: &str) -> anyhow::Result<()> {
        self.issued.lock().unwrap().remove(app);
        self.revoking.lock().unwrap().insert(app.to_string());
        (self.backend.revoke(app).await)
            .with_context(|| format!("revoke App {app}'s storage credentials"))
    }

    /// Revokes the credentials of App `app`, incarnation `created`, as it is
    /// deleted, and returns only once the store refuses every key it held,
    /// since one may honour a deleted key for a while. An App with no key
    /// left to load has none to wait for.
    pub async fn revoke_for_delete(&self, app: &str, created: u64) -> anyhow::Result<()> {
        // First, since this process may not hold the key and needs it after.
        let keys = self.keys(app, created).await?;
        let refused = async {
            {
                let _changing = self.changing.lock().await;
                self.revoked(app).await?;
            }
            let config = Config {
                bucket: self
                    .bucket(app)
                    .unwrap_or_else(|| self.config.bucket.clone()),
                ..self.config.clone()
            };
            let refused = keys.iter().map(|key| async {
                let store = crate::bucket::store(&config, key)?;
                (self.backend.revocation())
                    .refused(|| refuses_revoked(&store, app))
                    .await
            });
            futures::future::try_join_all(refused).await.map(drop)
        }
        .await;
        self.settle_revoke(app, refused)
    }

    /// Every key of its own that App `app`, incarnation `created`, holds or
    /// that the store may still honour: the one in use, those it rotated off,
    /// and both of a rotation left half done.
    async fn keys(&self, app: &str, created: u64) -> anyhow::Result<Vec<Credentials>> {
        let Some(vault) = &self.vault else {
            return Ok(Vec::new());
        };
        let mut keys: Vec<Credentials> = Vec::new();
        let mut add = |found: Credentials| {
            if !self.is_own(&found)
                && !(keys.iter()).any(|key| key.access_key_id == found.access_key_id)
            {
                keys.push(found);
            }
        };
        let held = self.issued.lock().unwrap().get(app).cloned();
        if let Some((_, key)) = held.filter(|(incarnation, _)| *incarnation == created) {
            add(key);
        }
        // An object that no longer opens must not keep the App from being
        // deleted; the store revokes by the App's name, not by the key.
        for sealed in [Vault::key(app, created), Vault::pending_key(app, created)] {
            let Some(ciphertext) = vault.bucket()?.get(&sealed).await? else {
                continue;
            };
            match vault.stored_keys(&ciphertext) {
                Ok(stored) => stored.into_iter().for_each(&mut add),
                Err(error) => eprintln!(
                    "organismd: could not read {sealed}, so App {app}'s delete can't check that the store refuses its key: {error:#}"
                ),
            }
        }
        Ok(keys)
    }

    /// Reports `revoked` in status: the App stays `revoking` until it is Ok.
    fn settle_revoke(&self, app: &str, revoked: anyhow::Result<()>) -> anyhow::Result<()> {
        match &revoked {
            Ok(()) => {
                self.revoking.lock().unwrap().remove(app);
                self.errors.lock().unwrap().remove(app);
            }
            Err(error) => self.failed(app, format!("{error:#}")),
        }
        revoked
    }

    /// Whether Apps hold credentials of their own that the store can
    /// rotate.
    pub fn rotates(&self) -> bool {
        self.vault.is_some() && self.backend.rotates()
    }

    /// Issues and proves new credentials for App `app`, incarnation
    /// `created`, beside those it holds, and holds and stores them in their
    /// place, so its next Instance runs on them. Returns the old ones, which
    /// keep working until [`AppCredentials::retire`] or
    /// [`AppCredentials::restore`]. An App left on organismd's own by
    /// [`Self::migrate`] is issued credentials of its own instead.
    pub async fn rotate(&self, app: &str, created: u64) -> anyhow::Result<Credentials> {
        let _changing = self.changing.lock().await;
        let vault = self
            .vault
            .as_ref()
            .context("shared credentials aren't rotated")?;
        let old = self.ensured(app, created).await?;
        // An earlier rotation left half done keeps its old key live and its
        // record would be overwritten by this one, leaking that key: settle
        // it first, and refuse this rotation while it cannot be.
        self.settled(app, created).await.with_context(|| {
            format!("settle App {app}'s earlier storage rotation before rotating again")
        })?;
        let new = match self.is_own(&old) {
            true => self.backend.issue(app).await,
            false => self.backend.rotate(app, &old).await,
        }
        .with_context(|| format!("issue App {app} new storage credentials"))?;
        // The record comes first, before anything can fail or crash with the
        // new key live and unrecorded.
        let kept = async {
            vault.save_pending(app, created, &old, &new).await?;
            self.backend.probe(app, &new).await?;
            let retired = self.retiring(vault, app, created, &old).await?;
            vault.save(app, created, &new, retired).await
        }
        .await;
        if let Err(error) = kept {
            match self.revoke_new(app, &old, &new).await {
                Ok(()) => {
                    let _ = vault.remove_pending(app, created).await;
                }
                // The record stays, so the next rotation or restart revokes
                // the new key, which the App doesn't hold.
                Err(revoke) => {
                    eprintln!(
                        "organismd: could not revoke App {app}'s new storage credentials after the rotation failed: {revoke:#}"
                    );
                    self.failed_unused_key(app, &revoke);
                }
            }
            return Err(error);
        }
        self.held(app, created, new);
        Ok(old)
    }

    /// The keys App `app`, incarnation `created`, rotated off, now that it
    /// moves off `key` too: a store may honour each for a while after it is
    /// revoked, so the App's delete waits for them as well.
    async fn retiring(
        &self,
        vault: &Vault,
        app: &str,
        created: u64,
        key: &Credentials,
    ) -> anyhow::Result<Vec<Stored>> {
        let held = vault.load_held(app, created).await?;
        let mut retired = held.map(|held| held.retired).unwrap_or_default();
        if !self.is_own(key) {
            retired.retain(|earlier| earlier.access_key_id != key.access_key_id);
            retired.push(Stored::of(key));
        }
        let forgotten = retired.len().saturating_sub(MAX_RETIRED);
        retired.drain(..forgotten);
        Ok(retired)
    }

    /// Revokes `old`, the credentials App `app` held before a rotation,
    /// once no Instance holds them; organismd's own, which an App left on them
    /// by [`Self::migrate`] held, are only no longer used.
    pub async fn retire(&self, app: &str, created: u64, old: &Credentials) -> anyhow::Result<()> {
        let _changing = self.changing.lock().await;
        self.retired(app, created, old).await
    }

    /// [`Self::retire`], under the `changing` lock.
    async fn retired(&self, app: &str, created: u64, old: &Credentials) -> anyhow::Result<()> {
        if !self.is_own(old) {
            // A store that is briefly unreachable shouldn't leave the old key
            // live until the next restart or rotation.
            let retry = Retry {
                attempts: 3,
                interval: Duration::from_millis(500),
            };
            if let Err(error) = retry.probe(|| self.backend.revoke_key(app, old)).await {
                let error = error.context(format!("revoke App {app}'s old storage credentials"));
                // The old key, possibly leaked, survives: say so in
                // status until a later retire revokes it.
                self.failed(app, format!("{error:#}"));
                return Err(error);
            }
            self.errors.lock().unwrap().remove(app);
        }
        match &self.vault {
            Some(vault) => vault.remove_pending(app, created).await,
            None => Ok(()),
        }
    }

    /// Finishes or undoes a rotation a stopped organismd left half done,
    /// before App `app`, incarnation `created`, starts: holding the new
    /// credentials, it revokes the old; still on the old, it revokes the new.
    /// Never run while a rotation of the App is in flight (the caller holds
    /// the App's Roll lock).
    pub async fn settle(&self, app: &str, created: u64) -> anyhow::Result<()> {
        let _changing = self.changing.lock().await;
        self.settled(app, created).await
    }

    /// [`Self::settle`], under the `changing` lock.
    async fn settled(&self, app: &str, created: u64) -> anyhow::Result<()> {
        let Some(vault) = &self.vault else {
            return Ok(());
        };
        let Some((old, new)) = vault.load_pending(app, created).await? else {
            return Ok(());
        };
        let held = vault.load(app, created).await?;
        if held
            .as_ref()
            .is_some_and(|held| held.access_key_id == new.access_key_id)
        {
            return self.retired(app, created, &old).await;
        }
        // Nothing stored (the App runs on organismd's own) or still on the
        // old key: nothing holds `new`, which a crash left live.
        if held
            .as_ref()
            .is_none_or(|held| held.access_key_id == old.access_key_id)
        {
            self.revoke_new(app, &old, &new)
                .await
                .with_context(|| format!("revoke App {app}'s unused new storage credentials"))?;
            self.unused_key_revoked(app);
        }
        vault.remove_pending(app, created).await
    }

    /// Puts App `app`, incarnation `created`, back on `old` after a
    /// rotation whose Roll failed, and revokes the credentials it rotated
    /// to. An App rotated off organismd's own goes back to them, with
    /// nothing stored.
    pub async fn restore(&self, app: &str, created: u64, old: &Credentials) -> anyhow::Result<()> {
        let _changing = self.changing.lock().await;
        let vault = self
            .vault
            .as_ref()
            .context("shared credentials aren't rotated")?;
        match self.is_own(old) {
            true => {
                vault.remove(app, created).await?;
                self.failed(
                    app,
                    "stays on organismd's own storage credentials: the Roll onto its own failed"
                        .to_string(),
                );
            }
            false => {
                // The Instance may have read the new one.
                let new = self.get(app).unwrap_or_else(|| old.clone());
                let retired = self.retiring(vault, app, created, &new).await?;
                vault.save(app, created, old, retired).await?;
            }
        }
        let new = (self.issued.lock().unwrap()).insert(app.to_string(), (created, old.clone()));
        if let Some((_, new)) = new.filter(|(_, new)| new.access_key_id != old.access_key_id) {
            // The record stays while the new key does, for settle.
            self.revoke_new(app, old, &new)
                .await
                .with_context(|| format!("revoke App {app}'s unused new storage credentials"))?;
        }
        vault.remove_pending(app, created).await
    }
}

/// Why issuing or revoking an App's credentials last failed.
struct StatusError {
    /// An unused new key could not be revoked and is still live.
    unused_key: bool,
    message: String,
}

/// Issued credentials, encrypted to the secrets identity, at
/// `_organism/secrets/<app>/<created>/storage-credentials.age`: beside the
/// App's Brokered secrets, so the App's delete removes them with its
/// secrets, after revoking them, and keyed by incarnation, so an App
/// created again under the name never reuses them.
struct Vault {
    sealer: Sealer,
    bucket: Option<Bucket>,
}

#[derive(serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
struct Stored {
    access_key_id: String,
    secret_access_key: String,
}

impl Stored {
    fn of(credentials: &Credentials) -> Self {
        Self {
            access_key_id: credentials.access_key_id.clone(),
            secret_access_key: credentials.secret_access_key.clone(),
        }
    }

    fn credentials(self) -> Credentials {
        Credentials {
            access_key_id: self.access_key_id,
            secret_access_key: self.secret_access_key,
            session_token: None,
        }
    }
}

/// What is stored of an App's credentials.
#[derive(serde::Serialize, serde::Deserialize)]
struct Held {
    #[serde(flatten)]
    key: Stored,
    /// The last [`MAX_RETIRED`] keys the App rotated off, oldest first.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    retired: Vec<Stored>,
}

/// How many keys an App rotated off are kept: more than it can rotate off
/// while a store still honours the first.
const MAX_RETIRED: usize = 16;

/// A rotation in flight, stored before the App's credentials move from `old`
/// to `new`, so a restarted organismd can finish it (revoke `old`) or undo
/// it (revoke `new`) by which of the two the App holds.
#[derive(serde::Serialize, serde::Deserialize)]
struct Pending {
    old: Stored,
    new: Stored,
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
        let held = self.load_held(app, created).await?;
        Ok(held.map(|held| held.key.credentials()))
    }

    async fn load_held(&self, app: &str, created: u64) -> anyhow::Result<Option<Held>> {
        let Some(ciphertext) = self.bucket()?.get(&Self::key(app, created)).await? else {
            return Ok(None);
        };
        let plaintext = (self.sealer.open(&ciphertext))
            .with_context(|| format!("decrypt App {app}'s storage credentials"))?;
        serde_json::from_slice(&plaintext)
            .map(Some)
            .with_context(|| format!("read App {app}'s decrypted storage credentials"))
    }

    /// The keys in either kind of object kept here.
    fn stored_keys(&self, ciphertext: &[u8]) -> anyhow::Result<Vec<Credentials>> {
        #[derive(serde::Deserialize)]
        #[serde(untagged)]
        enum Kept {
            Held(Held),
            Rotating(Pending),
        }
        let keys = match serde_json::from_slice(&self.sealer.open(ciphertext)?)? {
            Kept::Held(Held { key, mut retired }) => {
                retired.push(key);
                retired
            }
            Kept::Rotating(Pending { old, new }) => vec![old, new],
        };
        Ok(keys.into_iter().map(Stored::credentials).collect())
    }

    async fn remove(&self, app: &str, created: u64) -> anyhow::Result<()> {
        self.bucket()?
            .delete(&Self::key(app, created))
            .await
            .with_context(|| format!("remove App {app}'s stored storage credentials"))
    }

    fn pending_key(app: &str, created: u64) -> String {
        format!("_organism/secrets/{app}/{created}/storage-rotation.age")
    }

    async fn save_pending(
        &self,
        app: &str,
        created: u64,
        old: &Credentials,
        new: &Credentials,
    ) -> anyhow::Result<()> {
        let pending = Pending {
            old: Stored::of(old),
            new: Stored::of(new),
        };
        let ciphertext = (self.sealer.seal(&serde_json::to_vec(&pending)?))
            .with_context(|| format!("encrypt App {app}'s pending storage rotation"))?;
        self.bucket()?
            .put(&Self::pending_key(app, created), ciphertext)
            .await
            .with_context(|| format!("store App {app}'s pending storage rotation"))
    }

    async fn load_pending(
        &self,
        app: &str,
        created: u64,
    ) -> anyhow::Result<Option<(Credentials, Credentials)>> {
        let Some(ciphertext) = self.bucket()?.get(&Self::pending_key(app, created)).await? else {
            return Ok(None);
        };
        let plaintext = (self.sealer.open(&ciphertext))
            .with_context(|| format!("decrypt App {app}'s pending storage rotation"))?;
        let pending: Pending = serde_json::from_slice(&plaintext)
            .with_context(|| format!("read App {app}'s pending storage rotation"))?;
        Ok(Some((pending.old.credentials(), pending.new.credentials())))
    }

    async fn remove_pending(&self, app: &str, created: u64) -> anyhow::Result<()> {
        self.bucket()?
            .delete(&Self::pending_key(app, created))
            .await
            .with_context(|| format!("remove App {app}'s pending storage rotation"))
    }

    async fn save(
        &self,
        app: &str,
        created: u64,
        credentials: &Credentials,
        retired: Vec<Stored>,
    ) -> anyhow::Result<()> {
        let held = Held {
            key: Stored::of(credentials),
            retired,
        };
        let ciphertext = (self.sealer.seal(&serde_json::to_vec(&held)?))
            .with_context(|| format!("encrypt App {app}'s storage credentials"))?;
        self.bucket()?
            .put(&Self::key(app, created), ciphertext)
            .await
            .with_context(|| format!("store App {app}'s storage credentials"))
    }
}

/// Refuses `bucketPerApp` while any of `apps` (the Registry's, deleting ones
/// included) has data in its Prefix of `bucket`, organismd's own: nothing
/// copies a Prefix into a bucket of its own yet. An App that keeps its data
/// in its own bucket has no object there.
pub async fn check_existing_apps(
    mode: StorageMode,
    bucket: &dyn ObjectStore,
    apps: &[String],
) -> anyhow::Result<()> {
    if mode != StorageMode::BucketPerApp {
        return Ok(());
    }
    let mut stranded = Vec::new();
    for app in apps {
        let found = (bucket
            .list(Some(&Path::from(app.as_str())))
            .try_next()
            .await)
            .with_context(|| format!("list App {app}'s Prefix of this Organism's bucket"))?;
        if found.is_some() {
            stranded.push(app.as_str());
        }
    }
    if stranded.is_empty() {
        return Ok(());
    }
    anyhow::bail!(
        "storageCredentials.mode: bucketPerApp keeps each App in a bucket of its own, but Apps {} keep their data in Prefixes of this Organism's bucket, and organismd can't copy a Prefix into a bucket yet; keep mode \"prefix\" or \"shared\", or delete these Apps first",
        stranded.join(", ")
    )
}

/// Refuses a fresh install, one whose Registry holds no live App, that
/// leaves `storageCredentials` unset, naming the choices. An existing
/// install keeps `shared`, the old default, so upgrading never stops it.
pub fn check_unset(
    settings: Option<&StorageCredentialsConfig>,
    apps: &[String],
) -> anyhow::Result<()> {
    if settings.is_some() || !apps.is_empty() {
        return Ok(());
    }
    anyhow::bail!(
        "storageCredentials: unset on an Organism with no Apps yet; choose how each App's Instances reach the bucket: set storageCredentials.mode to \"prefix\" with backend \"minio\", \"aws\" or \"seaweedfs\" (each App gets credentials reaching only its Prefix; needs the secrets section), \"bucketPerApp\" with backend \"r2\" (a bucket of its own per App), or \"shared\" (every App holds organismd's own credentials, which reach every other App's Prefix and organismd's state)"
    )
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
/// read or delete neither organismd's state nor a sibling Prefix, and list
/// neither the whole bucket, a sibling Prefix nor organismd's state. A
/// write outside that lands is deleted again.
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
/// `store` holds write, read, delete and list nothing.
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
    // Nothing is there to read, so a read storage allowed fails as missing,
    // which counts as reaching it; a delete it allowed succeeds.
    for key in [
        format!("_organism/{PROBE_KEY}"),
        format!("{sibling}/{PROBE_KEY}"),
    ] {
        let path = Path::from(key.as_str());
        refused(store.get(&path).await, app, &format!("read {key}"))?;
        refused(store.delete(&path).await, app, &format!("delete {key}"))?;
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

/// Ok once `store`, holding a key App `app` was issued and that is now
/// revoked, refuses to write to its Prefix, which organismd empties next. A
/// bucket that is gone takes no write either.
async fn refuses_revoked(store: &dyn ObjectStore, app: &str) -> anyhow::Result<()> {
    let key = Path::from(format!("{app}/{PROBE_KEY}"));
    match store.put(&key, PutPayload::from_static(b"probe")).await {
        Err(
            object_store::Error::PermissionDenied { .. }
            | object_store::Error::Unauthenticated { .. }
            | object_store::Error::NotFound { .. },
        ) => Ok(()),
        Ok(_) => anyhow::bail!("the store still accepts App {app}'s revoked storage key"),
        Err(error) => Err(anyhow::Error::from(error).context(format!(
            "check that App {app}'s revoked storage key is refused"
        ))),
    }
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
        // carrying the status and S3's error code, and a refused delete,
        // sent as a DeleteObjects batch, as one carrying the key's code.
        Err(object_store::Error::Generic { source, .. })
            if (source.to_string().contains("403 Forbidden")
                && source.to_string().contains("<Code>AccessDenied</Code>"))
                || source.to_string().contains("(code: AccessDenied)") =>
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

/// The S3 endpoint, signing region and per-App bucket credentials the
/// Supervisor hands each App's Instances.
#[derive(Clone)]
pub struct StorageAccess {
    endpoint: Option<String>,
    region: String,
    credentials: Arc<AppCredentials>,
}

impl StorageAccess {
    pub fn new(config: &crate::config::Config, credentials: Arc<AppCredentials>) -> Self {
        Self {
            endpoint: config.endpoint.clone(),
            region: config.region.clone(),
            credentials,
        }
    }

    /// The bucket credentials each App's Instances hold.
    pub fn credentials(&self) -> &AppCredentials {
        &self.credentials
    }

    /// The configured S3 endpoint and signing region.
    pub(crate) fn storage_location(&self) -> (Option<&str>, &str) {
        (self.endpoint.as_deref(), &self.region)
    }
}

#[cfg(test)]
mod tests {
    use std::fmt;
    use std::ops::Range;

    use async_trait::async_trait;
    use bytes::Bytes;
    use futures::StreamExt as _;
    use futures::stream::BoxStream;
    use object_store::memory::InMemory;
    use object_store::{
        CopyOptions, GetOptions, GetResult, ListResult, MultipartUpload, ObjectMeta,
        PutMultipartOptions, PutOptions, PutResult,
    };

    use super::*;

    #[tokio::test]
    async fn a_key_is_dead_only_after_refusals_in_a_row() {
        // Each answer in turn, then refusals; how many tries it took.
        async fn tries(answers: &[bool], attempts: u32) -> Result<usize, String> {
            let tried = std::cell::Cell::new(0);
            let retry = Retry {
                attempts,
                interval: Duration::ZERO,
            };
            let settled = retry.refused(|| async {
                let refused = answers.get(tried.get()).copied().unwrap_or(true);
                tried.set(tried.get() + 1);
                anyhow::ensure!(refused, "accepted");
                Ok(())
            });
            settled.await.map_err(|error| error.to_string())?;
            Ok(tried.get())
        }
        assert_eq!(tries(&[], 10).await, Ok(3));
        assert_eq!(tries(&[false, true, true, false], 10).await, Ok(7));
        assert_eq!(tries(&[false; 10], 10).await, Err("accepted".into()));
        assert_eq!(
            tries(&[true, true, false, true, true], 5).await,
            Err("accepted".into())
        );
    }

    /// A store that refuses, as a scoped policy does, every key, and every
    /// listing, that doesn't start with `pattern`: `shop/` for a policy on
    /// `shop/*`, `shop` for a leaky one on `shop*`.
    #[derive(Debug)]
    struct Confined {
        inner: InMemory,
        pattern: String,
        /// An operation, `read` or `delete`, allowed everywhere, as a
        /// policy with a second, too wide statement would.
        leak: Option<&'static str>,
    }

    impl Confined {
        fn new(pattern: &str) -> Self {
            Self {
                inner: InMemory::new(),
                pattern: pattern.to_string(),
                leak: None,
            }
        }

        fn leaking(pattern: &str, leak: &'static str) -> Self {
            Self {
                leak: Some(leak),
                ..Self::new(pattern)
            }
        }

        fn allow(&self, operation: &str, location: &Path) -> object_store::Result<()> {
            match self.leak == Some(operation) {
                true => Ok(()),
                false => allow(&self.pattern, location, false),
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
            self.allow("read", location)?;
            self.inner.get_opts(location, options).await
        }

        async fn get_ranges(
            &self,
            location: &Path,
            ranges: &[Range<u64>],
        ) -> object_store::Result<Vec<Bytes>> {
            self.allow("read", location)?;
            self.inner.get_ranges(location, ranges).await
        }

        fn delete_stream(
            &self,
            locations: BoxStream<'static, object_store::Result<Path>>,
        ) -> BoxStream<'static, object_store::Result<Path>> {
            let pattern = self.pattern.clone();
            let leak = self.leak == Some("delete");
            let checked = locations.map(move |location| {
                let location = location?;
                if !leak {
                    allow(&pattern, &location, false)?;
                }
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
    async fn credentials_that_read_or_delete_outside_their_prefix_fail() {
        for (leak, outside) in [("read", "read _organism/"), ("delete", "delete _organism/")] {
            let store = Confined::leaking("shop/", leak);
            let error = probe(&store, "shop").await.unwrap_err().to_string();
            assert!(error.contains(outside), "{leak}: {error}");
        }
        // A read refused only for want of the object proves nothing.
        let error = probe_outside(&Confined::leaking("nothing/", "read"), "shop")
            .await
            .unwrap_err()
            .to_string();
        assert!(error.contains("failed without being refused"), "{error}");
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

    #[tokio::test]
    async fn bucket_per_app_is_refused_only_for_apps_with_data_in_their_prefix() {
        let apps = ["shop", "moved", "shop-2"].map(String::from);
        let bucket = InMemory::new();
        let check = |mode| check_existing_apps(mode, &bucket, &apps);
        // What organismd keeps of an App, or a sibling's Prefix, is no data
        // of the App's own.
        for key in ["_organism/apps/moved.json", "moved-2/data"] {
            bucket.put(&Path::from(key), "x".into()).await.unwrap();
        }
        check(StorageMode::BucketPerApp).await.unwrap();
        for key in ["shop/data", "shop-2/deep/data"] {
            bucket.put(&Path::from(key), "x".into()).await.unwrap();
        }
        let error = check(StorageMode::BucketPerApp).await.unwrap_err();
        assert_eq!(
            error.to_string(),
            "storageCredentials.mode: bucketPerApp keeps each App in a bucket of its own, but Apps shop, shop-2 keep their data in Prefixes of this Organism's bucket, and organismd can't copy a Prefix into a bucket yet; keep mode \"prefix\" or \"shared\", or delete these Apps first"
        );
        check(StorageMode::Prefix).await.unwrap();
        check(StorageMode::Shared).await.unwrap();
    }

    #[tokio::test]
    async fn bucket_per_app_is_refused_when_a_prefix_cannot_be_listed() {
        let bucket = Confined::new("nothing/");
        let error = check_existing_apps(StorageMode::BucketPerApp, &bucket, &["shop".into()])
            .await
            .unwrap_err();
        assert!(
            error.to_string().contains("list App shop's Prefix"),
            "{error:#}"
        );
    }

    #[test]
    fn an_unset_mode_is_refused_only_on_a_fresh_install() {
        let error = check_unset(None, &[]).unwrap_err().to_string();
        for choice in [
            r#""prefix" with backend "minio", "aws" or "seaweedfs""#,
            r#""bucketPerApp" with backend "r2""#,
            r#"or "shared""#,
        ] {
            assert!(error.contains(choice), "{choice} in {error}");
        }
        check_unset(None, &["shop".to_string()]).unwrap();
        let shared = StorageCredentialsConfig::default();
        check_unset(Some(&shared), &[]).unwrap();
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
            api_url: None,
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
