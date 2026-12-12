//! The secret broker (ADR 0005): each App's Brokered secrets, age-encrypted
//! in the bucket under `_organism/secrets/<app>/`, and the App tokens that
//! unlock them for that App's Workers alone.
//!
//! The identity that decrypts them is read from a file at startup, never from
//! organismd's environment, and is never logged or written anywhere. App
//! tokens are stored only as SHA-256 hashes, so the bucket alone reveals
//! neither a secret nor a usable token.

pub mod commit_sets;

use std::collections::{BTreeMap, HashMap};
use std::env;
use std::ffi::OsString;
use std::path::PathBuf;
use std::str::FromStr as _;
use std::sync::{Arc, Mutex};

use anyhow::{Context, bail};
use base64::Engine as _;
use base64::engine::general_purpose::URL_SAFE_NO_PAD as BASE64URL;
use object_store::path::Path;
use object_store::{PutMode, UpdateVersion};
use serde::{Deserialize, Serialize};
use sha2::{Digest as _, Sha256};
use tokio::sync::OwnedMutexGuard;

use crate::bucket::Bucket;
use crate::config::SecretsConfig;
use crate::token::{hex, random, same_secret};

/// The environment variable organismd refuses to start with: the identity
/// belongs in a file, which neither `/proc/<pid>/environ` nor a child
/// process's environment exposes.
pub const IDENTITY_ENV: &str = "ORGANISM_SECRETS_IDENTITY";

/// The systemd credential (`LoadCredential=`) in `$CREDENTIALS_DIRECTORY`
/// the identity is read from when `secrets.identityFile` is unset.
pub const IDENTITY_CREDENTIAL: &str = "organism-secrets-identity";

/// The refusal of every broker route on a daemon that brokers no secrets.
pub fn not_configured() -> String {
    format!(
        "the secret broker is not configured: set secrets.listen in the config, with the age identity in secrets.identityFile or the systemd credential {IDENTITY_CREDENTIAL}"
    )
}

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

/// Refuses to start with an identity in organismd's environment rather than
/// ignore one an operator meant to use.
pub fn refuse_identity_env() -> anyhow::Result<()> {
    if env::var_os(IDENTITY_ENV).is_some() {
        bail!(
            "{IDENTITY_ENV} is set, but organismd reads the secrets identity only from a file: move it to the file secrets.identityFile names, or to the systemd credential {IDENTITY_CREDENTIAL}, and unset {IDENTITY_ENV}"
        );
    }
    Ok(())
}

/// The age identity the Brokered secrets are encrypted to, read from
/// `secrets.identityFile`, else from the systemd credential in
/// `$CREDENTIALS_DIRECTORY`, so it sits in neither the config nor the
/// environment.
pub fn load_identity(settings: &SecretsConfig) -> anyhow::Result<age::x25519::Identity> {
    let path = identity_path(
        settings.identity_file.as_deref(),
        env::var_os("CREDENTIALS_DIRECTORY"),
    )?;
    read_identity(&path)
}

/// The secrets identity as the modules that encrypt with it use it: the
/// broker's secret sets, the storage-credentials `Vault` and sealed State
/// values. It never logs, displays or serializes what it encrypts, nor the
/// identity itself.
#[derive(Clone)]
pub struct Sealer {
    identity: age::x25519::Identity,
}

impl Sealer {
    pub fn new(identity: age::x25519::Identity) -> Self {
        Self { identity }
    }

    /// `plaintext`, age-encrypted to the identity's recipient; every call
    /// gives different bytes.
    pub fn seal(&self, plaintext: &[u8]) -> anyhow::Result<Vec<u8>> {
        age::encrypt(&self.identity.to_public(), plaintext).context("age-encrypt")
    }

    /// What [`Sealer::seal`] encrypted as `ciphertext`.
    pub fn open(&self, ciphertext: &[u8]) -> anyhow::Result<Vec<u8>> {
        age::decrypt(&self.identity, ciphertext).context("age-decrypt")
    }

    /// A 32-byte key for `purpose`, derived with HKDF-SHA256 from the
    /// identity, so it changes only with the identity and never needs
    /// storing. Distinct purposes give independent keys.
    pub fn derive(&self, purpose: &[u8]) -> [u8; 32] {
        use age::secrecy::ExposeSecret as _;
        use ring::hkdf;
        let secret = self.identity.to_string();
        let prk = hkdf::Salt::new(hkdf::HKDF_SHA256, b"organism secrets identity")
            .extract(secret.expose_secret().as_bytes());
        let mut key = [0; 32];
        prk.expand(&[purpose], hkdf::HKDF_SHA256)
            .and_then(|okm| okm.fill(&mut key))
            .expect("HKDF-SHA256 expands to 32 bytes");
        key
    }

    /// The hex HMAC-SHA256 of `message` under `key`.
    pub fn mac(key: &[u8; 32], message: &[u8]) -> String {
        let key = ring::hmac::Key::new(ring::hmac::HMAC_SHA256, key);
        hex(ring::hmac::sign(&key, message).as_ref())
    }
}

/// The file the identity is read from, when one is configured.
pub fn identity_file(settings: &SecretsConfig) -> Option<PathBuf> {
    identity_path(
        settings.identity_file.as_deref(),
        env::var_os("CREDENTIALS_DIRECTORY"),
    )
    .ok()
}

/// Where the identity is read from: the configured file, else the systemd
/// credential.
fn identity_path(
    configured: Option<&std::path::Path>,
    credentials: Option<OsString>,
) -> anyhow::Result<PathBuf> {
    if let Some(path) = configured {
        return Ok(path.to_path_buf());
    }
    let Some(directory) = credentials.filter(|directory| !directory.is_empty()) else {
        bail!(
            "secrets.listen is set, but the secrets identity is missing: set secrets.identityFile in the config, or pass organismd the systemd credential {IDENTITY_CREDENTIAL}"
        );
    };
    Ok(PathBuf::from(directory).join(IDENTITY_CREDENTIAL))
}

/// Reads the identity file at `path`; an error names the file, never what it
/// holds.
fn read_identity(path: &std::path::Path) -> anyhow::Result<age::x25519::Identity> {
    let context = || format!("read the secrets identity from {}", path.display());
    let text = std::fs::read_to_string(path).with_context(context)?;
    parse_identity(&text).with_context(context)
}

/// Parses an identity file the way `age-keygen` writes one: a single
/// `AGE-SECRET-KEY-1…` line among blank lines and `#` comments.
fn parse_identity(text: &str) -> anyhow::Result<age::x25519::Identity> {
    let mut keys = text
        .lines()
        .map(str::trim)
        .filter(|line| !line.is_empty() && !line.starts_with('#'));
    let (Some(key), None) = (keys.next(), keys.next()) else {
        bail!("the file must hold exactly one age X25519 identity");
    };
    // The parse error never repeats the identity itself.
    age::x25519::Identity::from_str(key)
        .map_err(|error| anyhow::anyhow!("not an age X25519 identity: {error}"))
}

pub struct Broker {
    /// Fenced by the Bucket lease; every write runs under its fence.
    bucket: Bucket,
    /// Unset when the daemon runs without a secret broker.
    sealer: Option<Sealer>,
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
    pub fn new(bucket: Bucket, sealer: Option<Sealer>, origin: Option<String>) -> Self {
        Self {
            bucket,
            sealer,
            origin,
            locks: Mutex::default(),
        }
    }

    pub fn commit_sealer(&self) -> Option<&Sealer> {
        self.sealer.as_ref()
    }

    /// Whether the daemon was given an identity to broker secrets with.
    pub fn configured(&self) -> bool {
        self.sealer.is_some()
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
        let ciphertext = self.seal(secrets)?;
        let path = Path::from(scoped_secrets_key(app, created));
        let mode = self.bucket.mode_for(&path).await?;
        self.bucket
            .put_conditional(&path, ciphertext, mode)
            .await
            .with_context(|| format!("write App {app}'s secrets"))?;
        Ok(())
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
        let ciphertext = self.seal(previous)?;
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
        let previous = self.open(
            &encrypted,
            || format!("decrypt App {app}'s secret repair intent"),
            || format!("read App {app}'s secret repair intent"),
        )?;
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
        let Some((body, version)) = self.bucket.get_versioned(&path).await? else {
            return Ok(None);
        };
        let intent = serde_json::from_slice(&body)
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
        self.bucket
            .put_conditional(&path, body, mode)
            .await
            .with_context(|| format!("write App {app}'s secret repair intent"))?;
        Ok(())
    }

    /// Issues a new App token for `app`; a `managed` one belongs to a
    /// Commit's Deployment.
    pub async fn issue(&self, _held: &Held, app: &str, managed: bool) -> anyhow::Result<Issued> {
        self.sealer()?;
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
        self.sealer()?;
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
        self.sealer()?;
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
        self.sealer()?;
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
        self.open(
            &ciphertext,
            || format!("decrypt App {app}'s secrets"),
            || format!("read App {app}'s decrypted secrets"),
        )
    }

    /// A secret set, encrypted to the broker's identity.
    fn seal(&self, secrets: &BTreeMap<String, String>) -> anyhow::Result<Vec<u8>> {
        let plaintext = serde_json::to_vec(secrets)?;
        (self.sealer()?.seal(&plaintext)).context("encrypt the App's secrets")
    }

    /// The secret set [`Broker::seal`] encrypted as `ciphertext`; `decrypt`
    /// and `parse` describe the two steps that may fail.
    fn open(
        &self,
        ciphertext: &[u8],
        decrypt: impl FnOnce() -> String,
        parse: impl FnOnce() -> String,
    ) -> anyhow::Result<BTreeMap<String, String>> {
        let plaintext = self.sealer()?.open(ciphertext).with_context(decrypt)?;
        serde_json::from_slice(&plaintext).with_context(parse)
    }

    fn sealer(&self) -> anyhow::Result<&Sealer> {
        self.sealer
            .as_ref()
            .ok_or_else(|| anyhow::anyhow!(not_configured()))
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_sealer_round_trips_and_derives_independent_keys() {
        let (identity, key) = generated();
        let sealer = Sealer::new(identity.clone());
        let sealed = sealer.seal(b"sk-live-1").unwrap();
        assert_ne!(
            sealer.seal(b"sk-live-1").unwrap(),
            sealed,
            "age is randomized"
        );
        assert_eq!(sealer.open(&sealed).unwrap(), b"sk-live-1");
        let stranger = Sealer::new(age::x25519::Identity::generate());
        assert!(stranger.open(&sealed).is_err());

        // The same identity derives the same key, another purpose another.
        assert_eq!(sealer.derive(b"a"), Sealer::new(identity).derive(b"a"));
        assert_ne!(sealer.derive(b"a"), sealer.derive(b"b"));
        assert_ne!(sealer.derive(b"a"), stranger.derive(b"a"));
        let derived = hex(&sealer.derive(b"a"));
        assert!(!key.to_lowercase().contains(&derived[..16]));
        let mac = Sealer::mac(&sealer.derive(b"a"), b"value");
        assert_eq!(mac, Sealer::mac(&sealer.derive(b"a"), b"value"));
        assert_ne!(mac, Sealer::mac(&sealer.derive(b"b"), b"value"));
        assert_eq!(mac.len(), 64);
    }

    #[test]
    fn validates_secret_names() {
        let set = |name: &str| BTreeMap::from([(name.to_string(), "value".to_string())]);
        assert!(validate(&set("API_KEY")).is_ok());
        assert!(validate(&set("_private2")).is_ok());
        for bad in ["", "2FA", "api-key", "a.b", "é"] {
            assert!(validate(&set(bad)).is_err(), "{bad:?}");
        }
    }

    /// A fresh identity and its `AGE-SECRET-KEY-1…` text.
    fn generated() -> (age::x25519::Identity, String) {
        use age::secrecy::ExposeSecret as _;
        let identity = age::x25519::Identity::generate();
        let key = identity.to_string().expose_secret().to_string();
        (identity, key)
    }

    /// The whole error chain of a refused identity, which has no `Debug`.
    fn refusal(loaded: anyhow::Result<age::x25519::Identity>) -> String {
        let Err(error) = loaded else {
            panic!("the identity was accepted");
        };
        format!("{error:#}")
    }

    #[test]
    fn prefers_the_configured_identity_file_to_the_credential() {
        let configured = std::path::Path::new("/etc/organism/identity");
        let credentials = || Some(OsString::from("/run/credentials/organismd.service"));
        let path = identity_path(Some(configured), credentials()).unwrap();
        assert_eq!(path, configured);
        let path = identity_path(None, credentials()).unwrap();
        assert_eq!(
            path,
            PathBuf::from("/run/credentials/organismd.service").join(IDENTITY_CREDENTIAL)
        );
        for credentials in [None, Some(OsString::new())] {
            let error = identity_path(None, credentials).unwrap_err().to_string();
            assert!(error.contains("secrets.identityFile"), "{error}");
            assert!(error.contains(IDENTITY_CREDENTIAL), "{error}");
        }
    }

    #[test]
    fn parses_an_age_keygen_identity_file() {
        let (identity, key) = generated();
        let file = format!(
            "# created: 2026-01-01T00:00:00Z\n# public key: {}\n{key}\n",
            identity.to_public()
        );
        let public = identity.to_public().to_string();
        assert_eq!(
            parse_identity(&file).unwrap().to_public().to_string(),
            public
        );
        let padded = format!("\n  {key}  \n\n");
        assert_eq!(
            parse_identity(&padded).unwrap().to_public().to_string(),
            public
        );
    }

    #[test]
    fn refuses_an_identity_file_without_exactly_one_valid_key() {
        let (_, key) = generated();
        for text in [
            String::new(),
            "# public key: age1…\n".to_string(),
            format!("{key}\n{key}\n"),
            "AGE-SECRET-KEY-1NOTAKEY\n".to_string(),
        ] {
            let error = refusal(parse_identity(&text));
            assert!(!error.contains("NOTAKEY"), "{error}");
            assert!(!error.contains(&key), "the error repeated the identity");
        }
    }

    #[test]
    fn names_a_missing_or_invalid_identity_file_but_never_its_content() {
        let dir = tempfile::TempDir::new().unwrap();
        let missing = dir.path().join("missing");
        let error = refusal(read_identity(&missing));
        assert!(error.contains(&missing.display().to_string()), "{error}");

        let path = dir.path().join(IDENTITY_CREDENTIAL);
        std::fs::write(&path, "AGE-SECRET-KEY-1NOTAKEY\n").unwrap();
        let error = refusal(read_identity(&path));
        assert!(error.contains(&path.display().to_string()), "{error}");
        assert!(!error.contains("NOTAKEY"), "{error}");

        let (identity, key) = generated();
        std::fs::write(&path, format!("{key}\n")).unwrap();
        let read = read_identity(&path).unwrap();
        assert_eq!(
            read.to_public().to_string(),
            identity.to_public().to_string()
        );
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
