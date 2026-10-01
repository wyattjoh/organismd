//! The secret broker (ADR 0005): each App's Brokered secrets, age-encrypted
//! in the bucket under `_organism/secrets/<app>/`, and the App tokens that
//! unlock them for that App's Workers alone.
//!
//! The identity that decrypts them comes from organismd's environment and is
//! never logged or written anywhere. App tokens are stored only as SHA-256
//! hashes, so the bucket alone reveals neither a secret nor a usable token.

use std::collections::{BTreeMap, HashMap};
use std::env;
use std::str::FromStr as _;
use std::sync::{Arc, Mutex};

use anyhow::{Context, bail};
use base64::Engine as _;
use base64::engine::general_purpose::URL_SAFE_NO_PAD as BASE64URL;
use object_store::path::Path;
use object_store::{
    ObjectStore as _, ObjectStoreExt as _, PutMode, PutOptions, PutPayload, UpdateVersion,
};
use serde::{Deserialize, Serialize};
use sha2::{Digest as _, Sha256};
use tokio::sync::OwnedMutexGuard;

use crate::api::same_secret;
use crate::bucket::Bucket;
use crate::lease;

/// The daemon's environment variable holding the age identity
/// (`AGE-SECRET-KEY-1…`) Brokered secrets are encrypted to.
pub const IDENTITY_ENV: &str = "ORGANISM_SECRETS_IDENTITY";

/// `_` never appears in an App name, so no Prefix collides with this one.
const SECRETS: &str = "_organism/secrets";

/// The most secrets one App may hold.
const MAX_SECRETS: usize = 256;
/// The longest secret name.
const MAX_NAME_BYTES: usize = 256;
/// A repair retries if an earlier abandoned write lands during its read/PUT.
const REPAIR_ATTEMPTS: usize = 3;
/// The random bytes in an App token's id and in its secret part.
const TOKEN_ID_BYTES: usize = 8;
const TOKEN_SECRET_BYTES: usize = 32;

/// One App's broker lock, held; see [`Broker::lock`].
pub type Held = OwnedMutexGuard<()>;

/// A durable intent, written before a secret PUT. The previous set is age-
/// encrypted even in this metadata; `nonce` keeps conditional ETags fresh.
#[derive(Clone, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct Intent {
    pending: bool,
    previous: String,
    nonce: String,
}

/// The age identity the Brokered secrets are encrypted to, read from the
/// daemon's environment so it never sits in the config file.
pub fn identity_from_env() -> anyhow::Result<age::x25519::Identity> {
    let Some(identity) = env::var(IDENTITY_ENV)
        .ok()
        .filter(|identity| !identity.trim().is_empty())
    else {
        bail!(
            "secrets.listen is set, but the secrets identity is missing: set {IDENTITY_ENV} in organismd's environment"
        );
    };
    // The parse error never repeats the identity itself.
    age::x25519::Identity::from_str(identity.trim())
        .map_err(|error| anyhow::anyhow!("{IDENTITY_ENV} is not an age X25519 identity: {error}"))
}

pub struct Broker {
    /// Fenced by the Bucket lease; every write runs under its fence.
    bucket: Bucket,
    /// Unset when the daemon runs without a secret broker.
    identity: Option<age::x25519::Identity>,
    /// The secrets endpoint's origin, such as `http://127.0.0.1:7443`.
    origin: Option<String>,
    /// One lock per App name, held across each change to that App's secrets
    /// or tokens, across an App delete's removal of them, and across each
    /// fetch, so a change that saw the App live can't land after its delete
    /// removed them, and a fetch reads its token check and secrets from one
    /// state. No App ever waits on another's.
    locks: Mutex<HashMap<String, Arc<tokio::sync::Mutex<()>>>>,
}

/// An App token as issued, the only time its value is seen.
#[derive(Serialize)]
pub struct Issued {
    pub id: String,
    pub token: String,
    /// Where the App's Workers fetch their secrets with it.
    pub url: Option<String>,
}

/// The App tokens that may fetch one App's secrets, as their hashes.
#[derive(Default, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct Tokens {
    tokens: Vec<TokenHash>,
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct TokenHash {
    id: String,
    /// The hex SHA-256 of the whole token.
    sha256: String,
    /// Issued by a Commit for its Deployment, which revokes it once another
    /// Commit's Deployment replaces that one.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    managed: bool,
}

impl Broker {
    pub fn new(
        bucket: Bucket,
        identity: Option<age::x25519::Identity>,
        origin: Option<String>,
    ) -> Self {
        Self {
            bucket,
            identity,
            origin,
            locks: Mutex::default(),
        }
    }

    /// Whether the daemon was given an identity to broker secrets with.
    pub fn configured(&self) -> bool {
        self.identity.is_some()
    }

    /// The URL `app`'s Workers fetch their secrets from.
    pub fn url(&self, app: &str) -> Option<String> {
        self.origin
            .as_ref()
            .map(|origin| format!("{origin}/apps/{app}/secrets"))
    }

    /// Serializes changes to `app`'s secrets and tokens, and reads of them.
    /// Check that the App is live while holding it.
    pub async fn lock(&self, app: &str) -> Held {
        let lock = {
            let mut locks = self.locks.lock().unwrap();
            // Every holder and waiter keeps its own reference, so a lock only
            // the map refers to is idle and can go.
            locks.retain(|_, lock| Arc::strong_count(lock) > 1);
            locks.entry(app.to_string()).or_default().clone()
        };
        lock.lock_owned().await
    }

    /// Replaces the App's secret set with `secrets`.
    pub async fn set(
        &self,
        _held: &Held,
        app: &str,
        created: u64,
        secrets: &BTreeMap<String, String>,
    ) -> anyhow::Result<()> {
        self.put_set(app, created, secrets).await
    }

    async fn put_set(
        &self,
        app: &str,
        created: u64,
        secrets: &BTreeMap<String, String>,
    ) -> anyhow::Result<()> {
        let identity = self.identity()?;
        let plaintext = serde_json::to_vec(secrets)?;
        let ciphertext =
            age::encrypt(&identity.to_public(), &plaintext).context("encrypt the App's secrets")?;
        let path = Path::from(scoped_secrets_key(app, created));
        let store = self.bucket.store();
        let mode = match store.head(&path).await {
            Ok(meta) => PutMode::Update(UpdateVersion {
                e_tag: meta.e_tag,
                version: meta.version,
            }),
            Err(object_store::Error::NotFound { .. }) => PutMode::Create,
            Err(error) => return Err(error.into()),
        };
        lease::guard(self.bucket.fence(), async {
            store
                .put_opts(
                    &path,
                    PutPayload::from(ciphertext),
                    PutOptions {
                        mode,
                        ..PutOptions::default()
                    },
                )
                .await?;
            Ok(())
        })
        .await
        .with_context(|| format!("write App {app}'s secrets"))
    }

    /// Reads the current set without a token. A caller holds the App's broker
    /// lock, so this is the fallback if a following write is abandoned.
    pub async fn snapshot(
        &self,
        _held: &Held,
        app: &str,
        created: u64,
    ) -> anyhow::Result<BTreeMap<String, String>> {
        self.finish_repair(app, created).await?;
        self.read_set(app, created).await
    }

    /// Write the age-encrypted snapshot to the bucket before sending a
    /// mutation. A crashed daemon's successor can therefore restore it even
    /// if the original conditional PUT is forwarded after restart.
    pub async fn begin_set(
        &self,
        _held: &Held,
        app: &str,
        created: u64,
        previous: &BTreeMap<String, String>,
    ) -> anyhow::Result<()> {
        let ciphertext = age::encrypt(
            &self.identity()?.to_public(),
            &serde_json::to_vec(previous)?,
        )?;
        let version = self.intent(app, created).await?.map(|(_, version)| version);
        self.write_intent(
            app,
            created,
            &Intent {
                pending: true,
                previous: BASE64URL.encode(ciphertext),
                nonce: String::new(),
            },
            version,
        )
        .await
    }

    /// Complete a confirmed write before reporting success. If this fails,
    /// the durable pending intent makes a later read restore the old set;
    /// no successful response has been sent yet.
    pub async fn accept_set(&self, _held: &Held, app: &str, created: u64) -> anyhow::Result<()> {
        let (mut intent, version) = self
            .intent(app, created)
            .await?
            .ok_or_else(|| anyhow::anyhow!("App {app}'s secret write has no intent"))?;
        if !intent.pending {
            bail!("App {app}'s secret write lost its intent");
        }
        intent.pending = false;
        self.write_intent(app, created, &intent, Some(version))
            .await
    }

    /// Restore before returning a refused write, or when a read finds an
    /// intent left pending after a crash. Both the repair and the intent's
    /// completion must land before the old value is served again.
    pub async fn restore(&self, _held: &Held, app: &str, created: u64) -> anyhow::Result<()> {
        self.finish_repair(app, created).await
    }

    async fn finish_repair(&self, app: &str, created: u64) -> anyhow::Result<()> {
        let Some((mut intent, version)) = self.intent(app, created).await? else {
            return Ok(());
        };
        if !intent.pending {
            return Ok(());
        }
        let encrypted = BASE64URL
            .decode(&intent.previous)
            .context("decode the secret repair intent")?;
        let plaintext = age::decrypt(self.identity()?, &encrypted)
            .with_context(|| format!("decrypt App {app}'s secret repair intent"))?;
        let previous: BTreeMap<String, String> = serde_json::from_slice(&plaintext)
            .with_context(|| format!("read App {app}'s secret repair intent"))?;
        for attempt in 1..=REPAIR_ATTEMPTS {
            match self.put_set(app, created, &previous).await {
                Ok(()) => break,
                Err(error) if attempt == REPAIR_ATTEMPTS => {
                    return Err(error.context(format!(
                        "restore App {app}'s secrets after an abandoned write"
                    )));
                }
                Err(_) => {}
            }
        }
        intent.pending = false;
        self.write_intent(app, created, &intent, Some(version))
            .await
            .with_context(|| format!("complete App {app}'s secret repair intent"))
    }

    async fn intent(
        &self,
        app: &str,
        created: u64,
    ) -> anyhow::Result<Option<(Intent, UpdateVersion)>> {
        let path = Path::from(intent_key(app, created));
        let result = match self.bucket.store().get(&path).await {
            Ok(result) => result,
            Err(object_store::Error::NotFound { .. }) => return Ok(None),
            Err(error) => return Err(error.into()),
        };
        let version = UpdateVersion {
            e_tag: result.meta.e_tag.clone(),
            version: result.meta.version.clone(),
        };
        let intent = serde_json::from_slice(&result.bytes().await?)
            .with_context(|| format!("read App {app}'s secret repair intent"))?;
        Ok(Some((intent, version)))
    }

    async fn write_intent(
        &self,
        app: &str,
        created: u64,
        intent: &Intent,
        version: Option<UpdateVersion>,
    ) -> anyhow::Result<()> {
        let path = Path::from(intent_key(app, created));
        let mode = version.map_or(PutMode::Create, PutMode::Update);
        let body = serde_json::to_vec(&Intent {
            nonce: hex(&random::<16>()?),
            ..intent.clone()
        })?;
        lease::guard(self.bucket.fence(), async {
            self.bucket
                .store()
                .put_opts(
                    &path,
                    PutPayload::from(body),
                    PutOptions {
                        mode,
                        ..PutOptions::default()
                    },
                )
                .await?;
            Ok(())
        })
        .await
        .with_context(|| format!("write App {app}'s secret repair intent"))
    }

    /// Issues a new App token for `app`; a `managed` one belongs to a
    /// Commit's Deployment.
    pub async fn issue(&self, _held: &Held, app: &str, managed: bool) -> anyhow::Result<Issued> {
        self.identity()?;
        let id = hex(&random::<TOKEN_ID_BYTES>()?);
        let token = format!("{id}.{}", BASE64URL.encode(random::<TOKEN_SECRET_BYTES>()?));
        let mut tokens = self.tokens(app).await?;
        tokens.tokens.push(TokenHash {
            id: id.clone(),
            sha256: hex(&Sha256::digest(token.as_bytes())),
            managed,
        });
        self.put_tokens(app, &tokens).await?;
        Ok(Issued {
            id,
            token,
            url: self.url(app),
        })
    }

    /// Revokes the App token `id`; `false` when the App has no such token.
    pub async fn revoke(&self, _held: &Held, app: &str, id: &str) -> anyhow::Result<bool> {
        self.identity()?;
        let mut tokens = self.tokens(app).await?;
        let before = tokens.tokens.len();
        tokens.tokens.retain(|held| held.id != id);
        if tokens.tokens.len() == before {
            return Ok(false);
        }
        self.put_tokens(app, &tokens).await?;
        Ok(true)
    }

    /// Revokes every token of `app` that a Commit issued, except those in
    /// `keep`, and returns how many it revoked. Tokens issued through the
    /// API are left alone.
    pub async fn revoke_managed_but(
        &self,
        _held: &Held,
        app: &str,
        keep: &[String],
    ) -> anyhow::Result<usize> {
        self.identity()?;
        let mut tokens = self.tokens(app).await?;
        let before = tokens.tokens.len();
        tokens
            .tokens
            .retain(|held| !held.managed || keep.contains(&held.id));
        let revoked = before - tokens.tokens.len();
        if revoked > 0 {
            self.put_tokens(app, &tokens).await?;
        }
        Ok(revoked)
    }

    /// Deletes every secret and token of `app`.
    pub async fn delete(&self, _held: &Held, app: &str) -> anyhow::Result<()> {
        // A pre-upgrade secrets.age write may still be in flight. Permanently
        // disable its legacy fallback before removing the App's keys, so a
        // recreated App cannot read a late legacy write.
        self.bucket
            .put(&retired_key(app), b"retired".to_vec())
            .await?;
        self.bucket
            .delete_prefix(&app_prefix(app))
            .await
            .with_context(|| format!("delete App {app}'s secrets and tokens"))?;
        Ok(())
    }

    /// The App's secrets, when `token` is one of its App tokens; `None`
    /// otherwise, whatever the reason, so a caller learns nothing about
    /// other Apps or revoked tokens.
    pub async fn fetch(
        &self,
        _held: &Held,
        app: &str,
        created: u64,
        token: &str,
    ) -> anyhow::Result<Option<BTreeMap<String, String>>> {
        self.identity()?;
        let Some((id, _)) = token.split_once('.') else {
            return Ok(None);
        };
        let presented = hex(&Sha256::digest(token.as_bytes()));
        let tokens = self.tokens(app).await?;
        let valid = tokens.tokens.iter().any(|held| {
            same_secret(held.id.as_bytes(), id.as_bytes())
                && same_secret(held.sha256.as_bytes(), presented.as_bytes())
        });
        if !valid {
            return Ok(None);
        }
        self.finish_repair(app, created).await?;
        Ok(Some(self.read_set(app, created).await?))
    }

    async fn read_set(&self, app: &str, created: u64) -> anyhow::Result<BTreeMap<String, String>> {
        let ciphertext = self.bucket.get(&scoped_secrets_key(app, created)).await?;
        let ciphertext = match ciphertext {
            Some(ciphertext) => Some(ciphertext),
            None if self.bucket.get(&retired_key(app)).await?.is_none() => {
                self.bucket.get(&secrets_key(app)).await?
            }
            None => None,
        };
        let Some(ciphertext) = ciphertext else {
            return Ok(BTreeMap::new());
        };
        let plaintext = age::decrypt(self.identity()?, &ciphertext)
            .with_context(|| format!("decrypt App {app}'s secrets"))?;
        serde_json::from_slice(&plaintext)
            .with_context(|| format!("read App {app}'s decrypted secrets"))
    }

    fn identity(&self) -> anyhow::Result<&age::x25519::Identity> {
        self.identity.as_ref().ok_or_else(|| {
            anyhow::anyhow!(
                "the secret broker is not configured: set secrets.listen in the config and {IDENTITY_ENV} in organismd's environment"
            )
        })
    }

    async fn tokens(&self, app: &str) -> anyhow::Result<Tokens> {
        let Some(body) = self.bucket.get(&tokens_key(app)).await? else {
            return Ok(Tokens::default());
        };
        serde_json::from_slice(&body).with_context(|| format!("read App {app}'s tokens"))
    }

    async fn put_tokens(&self, app: &str, tokens: &Tokens) -> anyhow::Result<()> {
        self.bucket
            .put(&tokens_key(app), serde_json::to_vec_pretty(tokens)?)
            .await
            .with_context(|| format!("write App {app}'s tokens"))
    }
}

/// Whether `token` has an issued App token's shape, checked before any lock
/// or bucket read so a bogus bearer costs nothing.
pub fn well_formed(token: &str) -> bool {
    let Some((id, secret)) = token.split_once('.') else {
        return false;
    };
    id.len() == TOKEN_ID_BYTES * 2
        && id
            .bytes()
            .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
        && BASE64URL
            .decode(secret)
            .is_ok_and(|bytes| bytes.len() == TOKEN_SECRET_BYTES)
}

/// Refuses a secret set Workers couldn't take as `env` bindings.
pub fn validate(secrets: &BTreeMap<String, String>) -> Result<(), String> {
    if secrets.len() > MAX_SECRETS {
        return Err(format!("an App may hold at most {MAX_SECRETS} secrets"));
    }
    for name in secrets.keys() {
        let mut bytes = name.bytes();
        let valid = name.len() <= MAX_NAME_BYTES
            && bytes
                .next()
                .is_some_and(|first| first.is_ascii_alphabetic() || first == b'_')
            && bytes.all(|byte| byte.is_ascii_alphanumeric() || byte == b'_');
        if !valid {
            return Err(format!(
                "{name:?} is not a valid secret name; use up to {MAX_NAME_BYTES} letters, digits, or underscores, not starting with a digit"
            ));
        }
    }
    Ok(())
}

fn app_prefix(app: &str) -> String {
    format!("{SECRETS}/{app}")
}

fn secrets_key(app: &str) -> String {
    format!("{SECRETS}/{app}/secrets.age")
}

fn intent_key(app: &str, created: u64) -> String {
    format!("{SECRETS}/{app}/{created}/intent.json")
}

fn scoped_secrets_key(app: &str, created: u64) -> String {
    format!("{SECRETS}/{app}/{created}/secrets.age")
}

fn retired_key(app: &str) -> String {
    format!("_organism/secrets-retired/{app}")
}

fn tokens_key(app: &str) -> String {
    format!("{SECRETS}/{app}/tokens.json")
}

fn random<const N: usize>() -> anyhow::Result<[u8; N]> {
    let mut bytes = [0; N];
    getrandom::getrandom(&mut bytes).context("read random bytes")?;
    Ok(bytes)
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|byte| format!("{byte:02x}")).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn validates_secret_names() {
        let set = |name: &str| BTreeMap::from([(name.to_string(), "value".to_string())]);
        assert!(validate(&set("API_KEY")).is_ok());
        assert!(validate(&set("_private2")).is_ok());
        for bad in ["", "2FA", "api-key", "a.b", "é"] {
            assert!(validate(&set(bad)).is_err(), "{bad:?}");
        }
    }

    #[test]
    fn recognizes_an_issued_tokens_shape() {
        let id = "0123456789abcdef";
        let secret = BASE64URL.encode([7; TOKEN_SECRET_BYTES]);
        assert!(well_formed(&format!("{id}.{secret}")));
        for bad in [
            String::new(),
            "not-a-token".to_string(),
            format!("{id}{secret}"),
            format!("0123456789ABCDEF.{secret}"),
            format!("{id}.{}", BASE64URL.encode([7; 16])),
            format!("{id}.{secret}!"),
        ] {
            assert!(!well_formed(&bad), "{bad:?}");
        }
    }
}
