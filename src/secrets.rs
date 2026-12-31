//! The daemon-only age identity for Commit bindings, sealed State and storage credentials.

pub mod commit_sets;

use std::env;
use std::ffi::OsString;
use std::os::unix::fs::MetadataExt as _;
use std::path::{Path, PathBuf};
use std::str::FromStr as _;

use crate::bucket::Bucket;
use crate::config::SecretsConfig;
use crate::public::check_private_file;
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
    load_from(
        settings.identity_file.as_deref(),
        env::var_os("CREDENTIALS_DIRECTORY"),
    )
}

/// [`load_identity`], with the environment's part passed in.
fn load_from(
    configured: Option<&Path>,
    credentials: Option<OsString>,
) -> anyhow::Result<age::x25519::Identity> {
    let (path, source) = identity_path(configured, credentials)?;
    read_identity(&path, source)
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
    .map(|(path, _)| path)
}

/// What named the identity file, which decides who may reach it.
#[derive(Clone, Copy, Debug, PartialEq)]
enum Source {
    /// `secrets.identityFile`.
    Configured,
    /// The systemd credential.
    Credential,
}

/// Where the identity is read from: the configured file, else the systemd
/// credential.
fn identity_path(
    configured: Option<&Path>,
    credentials: Option<OsString>,
) -> anyhow::Result<(PathBuf, Source)> {
    if let Some(path) = configured {
        return Ok((path.to_path_buf(), Source::Configured));
    }
    let Some(directory) = credentials.filter(|directory| !directory.is_empty()) else {
        bail!(
            "the secrets identity is missing: set secrets.identityFile in the config, or pass organismd the systemd credential {IDENTITY_CREDENTIAL}"
        );
    };
    let path = PathBuf::from(directory).join(IDENTITY_CREDENTIAL);
    Ok((path, Source::Credential))
}

/// Reads the identity file at `path`, once [`check_identity_file`] allows
/// it; an error names the file, never what it holds.
fn read_identity(path: &Path, source: Source) -> anyhow::Result<age::x25519::Identity> {
    let context = || format!("read the secrets identity from {}", path.display());
    check_identity_file(path, source).with_context(context)?;
    let text = std::fs::read_to_string(path).with_context(context)?;
    parse_identity(&text).with_context(context)
}

/// Refuses, before its contents are read, an identity file that other users
/// can reach. A symlink is judged by its target.
fn check_identity_file(path: &Path, source: Source) -> anyhow::Result<()> {
    // A missing file is reported as it is, without advice on its mode.
    let metadata = std::fs::metadata(path)?;
    match source {
        Source::Configured => {
            let what = format!("secrets.identityFile {}", path.display());
            check_private_file(path, &what).context(
                "secrets.identityFile must be a regular file that organismd's user owns (chown it) and no one else can reach",
            )?;
        }
        Source::Credential => check_credential(path, &metadata)?,
    }
    Ok(())
}

/// The rule for the systemd credential. systemd's `write_credential()`
/// (`src/core/exec-credential.c`) makes the file root's, mode 0400, and lets
/// the unit's `User=` read it through an ACL entry, whose mask shows as group
/// bits (0440); without ACL support it gives the file to that user instead.
/// So root may own it and a group may read it, but no one else may.
fn check_credential(path: &Path, metadata: &std::fs::Metadata) -> anyhow::Result<()> {
    let what = format!("the systemd credential {}", path.display());
    // systemd manages the file on a read-only mount, so it is not one to
    // chown or chmod.
    let remedy = "pass it with systemd's LoadCredential= or LoadCredentialEncrypted=, which set a safe owner and mode";
    if !metadata.is_file() {
        bail!("{what} is not a file, but must be a regular file; {remedy}");
    }
    // SAFETY: getuid has no preconditions and cannot fail.
    let uid = unsafe { libc::getuid() };
    if metadata.uid() != 0 && metadata.uid() != uid {
        bail!(
            "refusing {what}: it is owned by uid {}, not by root or organismd's uid {uid}; {remedy}",
            metadata.uid()
        );
    }
    if metadata.mode() & 0o007 != 0 {
        bail!(
            "refusing {what}: its mode is {:o}, but other users must have no access to it; {remedy}",
            metadata.mode() & 0o777
        );
    }
    Ok(())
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
    use std::os::unix::fs::PermissionsExt as _;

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
        assert_eq!(path, (configured.to_path_buf(), Source::Configured));
        let path = identity_path(None, credentials()).unwrap();
        let credential =
            PathBuf::from("/run/credentials/organismd.service").join(IDENTITY_CREDENTIAL);
        assert_eq!(path, (credential, Source::Credential));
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
        let error = refusal(read_identity(&missing, Source::Configured));
        assert!(error.contains(&missing.display().to_string()), "{error}");

        let path = dir.path().join(IDENTITY_CREDENTIAL);
        write_with_mode(&path, "AGE-SECRET-KEY-1NOTAKEY\n", 0o600);
        let error = refusal(read_identity(&path, Source::Configured));
        assert!(error.contains(&path.display().to_string()), "{error}");
        assert!(!error.contains("NOTAKEY"), "{error}");

        let (identity, key) = generated();
        write_with_mode(&path, &format!("{key}\n"), 0o600);
        let read = read_identity(&path, Source::Configured).unwrap();
        assert_eq!(
            read.to_public().to_string(),
            identity.to_public().to_string()
        );
    }

    fn set_mode(path: &Path, mode: u32) {
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(mode)).unwrap();
    }

    /// Replaces the file at `path`, whatever mode it was left with.
    fn write_with_mode(path: &Path, text: &str, mode: u32) {
        if path.exists() {
            set_mode(path, 0o600);
        }
        std::fs::write(path, text).unwrap();
        set_mode(path, mode);
    }

    /// Loads `path` as `source` names it; a credential goes by its fixed
    /// name, so `path` must end in it.
    fn load(path: &Path, source: Source) -> anyhow::Result<age::x25519::Identity> {
        match source {
            Source::Configured => load_from(Some(path), None),
            Source::Credential => {
                assert_eq!(path.file_name().unwrap(), IDENTITY_CREDENTIAL);
                load_from(None, Some(path.parent().unwrap().into()))
            }
        }
    }

    /// Asserts `path` is refused, untouched, with an error naming it and
    /// never `key`.
    fn assert_refused(path: &Path, source: Source, key: &str) -> String {
        let before = std::fs::metadata(path).unwrap();
        let error = refusal(load(path, source));
        let after = std::fs::metadata(path).unwrap();
        assert_eq!(after.mode(), before.mode(), "{error}");
        assert_eq!(after.uid(), before.uid(), "{error}");
        assert!(error.contains(&path.display().to_string()), "{error}");
        assert!(!error.contains(key), "the error repeated the identity");
        error
    }

    /// Loads an identity at each of `accepted`, and checks that each of
    /// `refused` is turned down for its mode and leaves the file alone.
    fn check_modes(source: Source, accepted: &[u32], refused: &[u32], remedy: &str) {
        let dir = tempfile::TempDir::new().unwrap();
        let path = dir.path().join(IDENTITY_CREDENTIAL);
        let (identity, key) = generated();
        let text = format!("{key}\n");
        write_with_mode(&path, &text, 0o600);
        for &mode in accepted {
            set_mode(&path, mode);
            let loaded = load(&path, source).unwrap();
            assert_eq!(
                loaded.to_public().to_string(),
                identity.to_public().to_string(),
                "{mode:o}"
            );
        }
        for &mode in refused {
            set_mode(&path, mode);
            let error = assert_refused(&path, source, &key);
            assert!(error.contains(&format!("mode is {mode:o}")), "{error}");
            assert!(error.contains(remedy), "{error}");
            set_mode(&path, 0o600);
            assert_eq!(std::fs::read_to_string(&path).unwrap(), text);
        }
    }

    #[test]
    fn a_configured_identity_file_is_its_owners_alone() {
        check_modes(
            Source::Configured,
            &[0o400, 0o600],
            &[0o640, 0o620, 0o610, 0o604, 0o602, 0o601],
            "chmod 600",
        );
    }

    #[test]
    fn a_systemd_credential_may_be_group_readable_but_closed_to_others() {
        check_modes(
            Source::Credential,
            &[0o400, 0o440, 0o600],
            &[0o604, 0o602, 0o601, 0o444],
            "LoadCredential=",
        );
    }

    #[test]
    fn a_directory_is_no_identity_file() {
        let dir = tempfile::TempDir::new().unwrap();
        let path = dir.path().join(IDENTITY_CREDENTIAL);
        std::fs::create_dir(&path).unwrap();
        set_mode(&path, 0o700);
        let (_, key) = generated();
        for source in [Source::Configured, Source::Credential] {
            let error = assert_refused(&path, source, &key);
            assert!(error.contains("not a file"), "{error}");
            assert!(error.contains("regular file"), "{error}");
        }
    }

    #[test]
    fn files_of_a_safe_mode_still_have_to_hold_one_identity() {
        let dir = tempfile::TempDir::new().unwrap();
        let path = dir.path().join(IDENTITY_CREDENTIAL);
        let (_, key) = generated();
        for source in [Source::Configured, Source::Credential] {
            let error = refusal(load(&path, source));
            assert!(error.contains("No such file"), "{error}");
            for (text, expected) in [
                (String::new(), "exactly one"),
                ("AGE-SECRET-KEY-1NOTAKEY\n".to_string(), "not an age"),
                (format!("{key}\n{key}\n"), "exactly one"),
            ] {
                write_with_mode(&path, &text, 0o600);
                let error = assert_refused(&path, source, &key);
                assert!(error.contains(expected), "{error}");
                assert!(!error.contains("NOTAKEY"), "{error}");
            }
            std::fs::remove_file(&path).unwrap();
        }
    }

    #[test]
    fn an_unreadable_identity_file_is_named() {
        // SAFETY: getuid has no preconditions and cannot fail.
        if unsafe { libc::getuid() } == 0 {
            eprintln!("skipped: root reads a file of mode 0200");
            return;
        }
        let dir = tempfile::TempDir::new().unwrap();
        let path = dir.path().join(IDENTITY_CREDENTIAL);
        let (_, key) = generated();
        write_with_mode(&path, &format!("{key}\n"), 0o200);
        for source in [Source::Configured, Source::Credential] {
            let error = assert_refused(&path, source, &key);
            assert!(error.contains("Permission denied"), "{error}");
        }
    }

    #[test]
    fn an_identity_file_that_is_not_utf_8_is_named_without_its_content() {
        let dir = tempfile::TempDir::new().unwrap();
        let path = dir.path().join(IDENTITY_CREDENTIAL);
        let (_, key) = generated();
        let mut bytes = format!("{key}\n").into_bytes();
        bytes.push(0xff);
        std::fs::write(&path, bytes).unwrap();
        set_mode(&path, 0o600);
        for source in [Source::Configured, Source::Credential] {
            let error = assert_refused(&path, source, &key);
            assert!(error.contains("valid UTF-8"), "{error}");
        }
    }

    #[test]
    fn an_unsafe_configured_file_never_falls_back_to_the_credential() {
        let dir = tempfile::TempDir::new().unwrap();
        let (_, key) = generated();
        let text = format!("{key}\n");
        let configured = dir.path().join("configured");
        write_with_mode(&configured, &text, 0o644);
        write_with_mode(&dir.path().join(IDENTITY_CREDENTIAL), &text, 0o400);
        let credentials = || Some(dir.path().as_os_str().to_os_string());
        assert!(load_from(None, credentials()).is_ok());
        let error = refusal(load_from(Some(&configured), credentials()));
        assert!(error.contains("secrets.identityFile"), "{error}");
        assert!(error.contains(&configured.display().to_string()), "{error}");
    }

    /// `/etc/hosts` stands for another user's file: root owns it, and
    /// others may read it.
    #[test]
    fn another_users_file_is_refused_unless_it_is_roots_credential() {
        let hosts = Path::new("/etc/hosts");
        // SAFETY: getuid has no preconditions and cannot fail.
        let ours = unsafe { libc::getuid() };
        let rooted = std::fs::metadata(hosts)
            .is_ok_and(|metadata| metadata.is_file() && metadata.uid() == 0);
        if ours == 0 || !rooted {
            eprintln!("skipped: needs an unprivileged uid and a root-owned /etc/hosts");
            return;
        }
        let error = refusal(load_from(Some(hosts), None));
        assert!(error.contains("/etc/hosts"), "{error}");
        assert!(error.contains("owned by uid 0"), "{error}");
        assert!(error.contains("chown"), "{error}");

        // As a credential it passes the owner check and fails on its mode.
        let error = refusal(read_identity(hosts, Source::Credential));
        assert!(!error.contains("owned by"), "{error}");
        assert!(error.contains("LoadCredentialEncrypted="), "{error}");
    }
}
