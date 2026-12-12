//! The daemon-only age identity for Commit bindings, sealed State and storage credentials.

pub mod commit_sets;

use std::env;
use std::ffi::OsString;
use std::path::PathBuf;
use std::str::FromStr as _;

use crate::bucket::Bucket;
use crate::config::SecretsConfig;
use crate::token::hex;
use anyhow::{Context, bail};

/// The environment variable organismd refuses to start with: the identity
/// belongs in a file, which neither `/proc/<pid>/environ` nor a child
/// process's environment exposes.
pub const IDENTITY_ENV: &str = "ORGANISM_SECRETS_IDENTITY";

/// The systemd credential (`LoadCredential=`) in `$CREDENTIALS_DIRECTORY`
/// the identity is read from when `secrets.identityFile` is unset.
pub const IDENTITY_CREDENTIAL: &str = "organism-secrets-identity";

/// `_` never appears in an App name, so no Prefix collides with this one.
const SECRETS: &str = "_organism/secrets";

/// Delete native sets and any legacy encrypted data only after the App stops
/// and its scoped storage credentials have been revoked.
pub async fn delete_app_sets(bucket: &Bucket, app: &str) -> anyhow::Result<()> {
    bucket
        .delete_prefix(&format!("{SECRETS}/{app}"))
        .await
        .with_context(|| format!("delete App {app}'s secret objects"))?;
    Ok(())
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

/// The age identity the secret sets are encrypted to, read from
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
/// Commit secret sets, the storage-credentials `Vault` and sealed State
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
            "the secrets identity is missing: set secrets.identityFile in the config, or pass organismd the systemd credential {IDENTITY_CREDENTIAL}"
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
}
