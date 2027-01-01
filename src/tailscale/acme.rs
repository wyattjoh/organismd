//! The Let's Encrypt account that every `tailscaled` of a data directory gets
//! its certificates with. Each would otherwise register one of its own, and
//! Let's Encrypt allows 10 new ones per IP address every 3 hours. `tailscaled`
//! uses the key it finds in [`KEY_FILE`], and registers an account only for a
//! key that has none.

use std::path::{Path, PathBuf};
use std::sync::Mutex;

use anyhow::{Context, anyhow, ensure};
use base64::Engine as _;
use base64::engine::general_purpose::STANDARD as BASE64;
use ring::rand::SystemRandom;
use ring::signature::{ECDSA_P256_SHA256_FIXED_SIGNING, EcdsaKeyPair};

use super::machine::create_state_dir;
use crate::public::write_atomic;

/// Where `tailscaled` keeps its account's key, in its state directory.
const KEY_FILE: &str = "certs/acme-account.key.pem";

/// The account's key, whose original is the shared node's. It is a secret:
/// never log it, and no sealed copy holds it.
pub(super) struct Account {
    original: PathBuf,
    /// Held while a key is looked for and written, so that nodes starting at
    /// once get the same one.
    writing: Mutex<()>,
}

impl Account {
    /// The account of the data directory whose shared node has its state in
    /// `state_dir`.
    pub fn new(state_dir: &Path) -> Self {
        Self {
            original: state_dir.join(KEY_FILE),
            writing: Mutex::default(),
        }
    }

    /// Gives the node in `state_dir`, whose `tailscaled` doesn't run, the
    /// account's key, making that first if need be. One that is there stays.
    pub fn share(&self, state_dir: &Path) -> anyhow::Result<()> {
        let _writing = self.writing.lock().unwrap();
        let path = state_dir.join(KEY_FILE);
        if exists(&path)? {
            return Ok(());
        }
        if !exists(&self.original)? {
            store(&self.original, new_key()?.as_bytes())?;
        }
        if path == self.original {
            return Ok(());
        }
        let key = std::fs::read(&self.original)
            .with_context(|| format!("read {}", self.original.display()))?;
        // With a broken one `tailscaled` would get no certificate at all.
        ensure!(
            String::from_utf8_lossy(&key).contains("PRIVATE KEY-----"),
            "{} holds no private key",
            self.original.display()
        );
        store(&path, &key)
    }
}

fn exists(path: &Path) -> anyhow::Result<bool> {
    (path.try_exists()).with_context(|| format!("inspect {}", path.display()))
}

fn store(path: &Path, key: &[u8]) -> anyhow::Result<()> {
    create_state_dir(path.parent().context("a file has a directory")?)?;
    write_atomic(path, key)
}

/// A new ECDSA P-256 key, as PKCS#8 in PEM.
fn new_key() -> anyhow::Result<String> {
    let key = EcdsaKeyPair::generate_pkcs8(&ECDSA_P256_SHA256_FIXED_SIGNING, &SystemRandom::new())
        .map_err(|_| anyhow!("generate an ACME account key"))?;
    let encoded = BASE64.encode(key.as_ref());
    let mut pem = String::from("-----BEGIN PRIVATE KEY-----\n");
    for (at, character) in encoded.chars().enumerate() {
        if at > 0 && at % 64 == 0 {
            pem.push('\n');
        }
        pem.push(character);
    }
    pem.push_str("\n-----END PRIVATE KEY-----\n");
    Ok(pem)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_new_key_is_a_p256_key_in_pem() {
        let pem = new_key().unwrap();
        let body: String = (pem.lines())
            .filter(|line| !line.starts_with("-----"))
            .collect();
        let key = BASE64.decode(body).unwrap();
        EcdsaKeyPair::from_pkcs8(&ECDSA_P256_SHA256_FIXED_SIGNING, &key, &SystemRandom::new())
            .unwrap();
        assert!(pem.starts_with("-----BEGIN PRIVATE KEY-----\n"));
        assert!(pem.ends_with("\n-----END PRIVATE KEY-----\n"));
        assert!(pem.lines().all(|line| line.len() <= 64));
    }

    #[test]
    fn an_unusable_original_is_neither_shared_nor_replaced() {
        let data = tempfile::tempdir().unwrap();
        let (shared, machine) = (data.path().join("shared"), data.path().join("machine"));
        store(&shared.join(KEY_FILE), b"broken").unwrap();
        let account = Account::new(&shared);
        account.share(&shared).unwrap();
        let error = account.share(&machine).unwrap_err().to_string();
        assert!(error.ends_with("holds no private key"), "{error}");
        assert!(!machine.exists());
        assert_eq!(std::fs::read(shared.join(KEY_FILE)).unwrap(), b"broken");
    }
}
