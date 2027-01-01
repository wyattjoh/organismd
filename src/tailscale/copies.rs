//! The sealed copy of each App machine's tailnet identity, kept in the bucket
//! so an App keeps its machine when the data directory is lost or another host
//! takes the Organism over (ADR 0035). It is sealed with the secrets identity,
//! as State's Redacted values are (ADR 0017), and read and written only under
//! the Bucket lease. Nothing here puts what a copy holds in an error.

use std::collections::BTreeMap;
use std::path::Path;

use anyhow::{Context, bail};
use base64::Engine as _;
use base64::engine::general_purpose::STANDARD;
use object_store::{PutMode, path::Path as Key};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sha2::{Digest as _, Sha256};

use crate::bucket::Bucket;
use crate::secrets::Sealer;
use crate::{lease, token};

/// Beside `_organism/secrets`, which a delete empties before the machine has
/// logged out.
const MACHINES: &str = "_organism/machines";

/// The file in a state directory that `tailscaled` keeps its state in, a map
/// from names to base64 values.
pub(super) const STATE_FILE: &str = "tailscaled.state";

/// What identifies a machine on the tailnet.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(super) struct Identity {
    /// The name it joined under.
    pub name: String,
    /// The entries of [`STATE_FILE`] that hold its keys and its profile, and
    /// neither its serve config nor anything `tailscaled` fetches again.
    state: BTreeMap<String, String>,
}

/// What a copy holds once opened.
#[derive(Serialize, Deserialize)]
struct Envelope {
    /// The object it was written as, so that it can't pass for another App's.
    at: String,
    identity: Identity,
    /// The machine is giving this identity up, to join as another device. It
    /// may be logged out already, or not yet.
    #[serde(default)]
    leaving: bool,
}

impl Identity {
    /// The identity in `state_dir` of the machine that joined as `name`. Its
    /// shields are up in it, whatever they are now, so a `tailscaled` started
    /// on it lets no connection in before organismd has looked at it.
    pub fn read(state_dir: &Path, name: &str) -> anyhow::Result<Self> {
        let path = state_dir.join(STATE_FILE);
        let state = std::fs::read(&path).with_context(|| format!("read {}", path.display()))?;
        Self::of(&state, name).with_context(|| format!("copy from {}", path.display()))
    }

    fn of(state: &[u8], name: &str) -> anyhow::Result<Self> {
        // serde's own errors can quote what they read.
        let state: BTreeMap<String, String> = serde_json::from_slice(state)
            .map_err(|_| anyhow::anyhow!("it isn't a map of plain values"))?;
        let decoded = |key: &str| -> anyhow::Result<Vec<u8>> {
            let value = state.get(key).with_context(|| format!("it has no {key}"))?;
            (STANDARD.decode(value)).map_err(|_| anyhow::anyhow!("its {key} isn't base64"))
        };
        let current = "_current-profile";
        let profile = String::from_utf8(decoded(current)?)
            .ok()
            .filter(|profile| profile.starts_with("profile-"))
            .context("it names no login profile")?;
        let mut prefs: Value = serde_json::from_slice(&decoded(&profile)?)
            .map_err(|_| anyhow::anyhow!("its login profile isn't JSON"))?;
        let key = prefs["Config"]["PrivateNodeKey"].as_str();
        if !key.is_some_and(|key| key.trim_start_matches("privkey:").contains(|c| c != '0')) {
            bail!("its login profile has no node key");
        }
        prefs["ShieldsUp"] = json!(true);
        decoded("_machinekey")?;
        let mut kept: BTreeMap<String, String> = state
            .into_iter()
            .filter(|(key, _)| ["_machinekey", "_profiles", current].contains(&key.as_str()))
            .collect();
        kept.insert(profile, STANDARD.encode(prefs.to_string()));
        Ok(Self {
            name: name.to_string(),
            state: kept,
        })
    }

    /// What [`STATE_FILE`] holds for a `tailscaled` to start as this machine.
    pub fn state_file(&self) -> Vec<u8> {
        json!(self.state).to_string().into_bytes()
    }
}

/// What a host holds of a machine in its state directory.
pub(super) struct Local {
    /// The identity, when it can be read.
    pub identity: Option<Identity>,
    /// The digests of the objects it may have made the App's copy.
    pub made: Vec<String>,
}

/// What a look for an App's copy found.
pub(super) enum Found {
    Nothing,
    /// The copy this host made, or one of the same identity to go on as.
    Ours,
    Other {
        identity: Identity,
        /// It has to log out before it logs in.
        leaving: bool,
        digest: String,
    },
}

/// Starts the marker that stands where a copy was retired. No age file starts
/// so.
const RETIRED: &str = "retired ";

fn retired(object: &[u8]) -> bool {
    object.starts_with(RETIRED.as_bytes())
}

/// Each differs from every other.
fn marker() -> anyhow::Result<Vec<u8>> {
    Ok(format!("{RETIRED}{}", token::hex(&token::random::<16>()?)).into_bytes())
}

fn digest(object: &[u8]) -> String {
    token::hex(&Sha256::digest(object))
}

/// The copies in the bucket.
pub struct Copies {
    bucket: Bucket,
    sealer: Option<Sealer>,
}

impl Copies {
    /// Only for the holder of the Bucket lease that fences `bucket`.
    pub fn new(bucket: Bucket, sealer: Option<Sealer>) -> Self {
        Self { bucket, sealer }
    }

    /// Whether copies are made: only with a secrets identity.
    pub(super) fn made(&self) -> bool {
        self.sealer.is_some()
    }

    /// The object that holds the copy of App `app`, the one numbered
    /// `created`.
    pub fn key(app: &str, created: u64) -> String {
        format!("{MACHINES}/{app}/{created}.age")
    }

    /// Whether App `app`, the one numbered `created`, has a copy, readable or
    /// not.
    pub async fn exists(bucket: &Bucket, app: &str, created: u64) -> anyhow::Result<bool> {
        let held = bucket.get(&Self::key(app, created)).await?;
        Ok(held.is_some_and(|held| !retired(&held)))
    }

    /// Looks for the App's copy, for a host that holds `local`, or nothing. One
    /// this host didn't make is newer than what it holds: the Organism has run
    /// elsewhere since. One that can't be read, or that was made for another
    /// App, is an error.
    pub(super) async fn look(
        &self,
        app: &str,
        created: u64,
        local: Option<Local>,
    ) -> anyhow::Result<Found> {
        let at = Self::key(app, created);
        let read = lease::guard(self.bucket.fence(), self.bucket.get(&at));
        let sealed = read
            .await
            .with_context(|| format!("look for its machine's sealed copy at {at}"))?;
        let Some(sealed) = sealed.filter(|sealed| !retired(sealed)) else {
            return Ok(Found::Nothing);
        };
        let digest = digest(&sealed);
        if local
            .as_ref()
            .is_some_and(|local| local.made.contains(&digest))
        {
            return Ok(Found::Ours);
        }
        let Envelope {
            identity, leaving, ..
        } = self.open(&at, &sealed).with_context(|| {
            format!(
                "its machine's sealed copy at {at} can't be used, and no other machine joins in its place; give organismd the secrets identity it was sealed with, or remove the machine from the tailnet and then that object"
            )
        })?;
        if !leaving && local.is_some_and(|local| local.identity.as_ref() == Some(&identity)) {
            return Ok(Found::Ours);
        }
        Ok(Found::Other {
            identity,
            leaving,
            digest,
        })
    }

    fn open(&self, at: &str, sealed: &[u8]) -> anyhow::Result<Envelope> {
        let sealer = (self.sealer.as_ref()).context("organismd has no secrets identity")?;
        let envelope: Envelope = serde_json::from_slice(&sealer.open(sealed)?)
            .map_err(|_| anyhow::anyhow!("what it holds isn't a machine's identity"))?;
        if envelope.at != at {
            bail!("it was made for another App");
        }
        Ok(envelope)
    }

    /// Makes `identity` the App's copy, unless it is already. `record` gets
    /// the digests of every object that may be this host's copy from then on,
    /// before the write and after it. Each write replaces only what this read,
    /// so one that the store applies late can't bring an identity back that
    /// was given up meanwhile.
    pub(super) async fn save(
        &self,
        app: &str,
        created: u64,
        identity: &Identity,
        record: impl Fn(&[String]) -> anyhow::Result<()>,
    ) -> anyhow::Result<()> {
        let path = Key::from(Self::key(app, created));
        let (held, mode) = self.held(&path).await?;
        if let Some(held) = &held
            && (self.open(path.as_ref(), held))
                .is_ok_and(|copy| copy.identity == *identity && !copy.leaving)
        {
            return record(&[digest(held)]);
        }
        let sealed = self.seal(&path, identity.clone(), false)?;
        self.replace(&path, held, sealed, mode, record).await
    }

    /// Marks the App's copy as of an identity its machine is giving up:
    /// `local`, what this host holds, or else the one the copy has. Until
    /// [`Self::clear`] a host that restores it has it log out before it joins.
    /// It writes even where it changes nothing or finds no copy, so that a
    /// write the store applies late finds another version, and fails.
    pub(super) async fn retire(
        &self,
        app: &str,
        created: u64,
        local: Option<Identity>,
        record: impl Fn(&[String]) -> anyhow::Result<()>,
    ) -> anyhow::Result<()> {
        let path = Key::from(Self::key(app, created));
        let retire = async {
            let (held, mode) = self.held(&path).await?;
            let opened = || Some(self.open(path.as_ref(), held.as_ref()?).ok()?.identity);
            let next = match local.or_else(opened) {
                Some(identity) if self.made() => self.seal(&path, identity, true)?,
                _ if self.made() || held.is_some() => marker()?,
                _ => return Ok(()),
            };
            self.replace(&path, held, next, mode, record).await
        };
        (retire.await).with_context(|| format!("retire its sealed copy at {path}"))
    }

    /// Puts a marker in place of the App's copy, once its machine has logged
    /// out of the identity in it.
    pub(super) async fn clear(&self, app: &str, created: u64) -> anyhow::Result<()> {
        let path = Key::from(Self::key(app, created));
        let clear = async {
            let (held, mode) = self.held(&path).await?;
            if held.is_some_and(|held| !retired(&held)) {
                self.bucket.put_conditional(&path, marker()?, mode).await?;
            }
            anyhow::Ok(())
        };
        (clear.await).with_context(|| format!("clear its sealed copy at {path}"))
    }

    /// What is at `path`, and the mode of a write that replaces only that.
    async fn held(&self, path: &Key) -> anyhow::Result<(Option<Vec<u8>>, PutMode)> {
        let read = lease::guard(self.bucket.fence(), self.bucket.get_versioned(path));
        Ok(match read.await? {
            None => (None, PutMode::Create),
            Some((held, version)) => (Some(held.to_vec()), PutMode::Update(version)),
        })
    }

    fn seal(&self, path: &Key, identity: Identity, leaving: bool) -> anyhow::Result<Vec<u8>> {
        let sealer = (self.sealer.as_ref()).context("organismd has no secrets identity")?;
        let envelope = Envelope {
            at: path.to_string(),
            identity,
            leaving,
        };
        sealer.seal(&serde_json::to_vec(&envelope)?)
    }

    async fn replace(
        &self,
        path: &Key,
        held: Option<Vec<u8>>,
        next: Vec<u8>,
        mode: PutMode,
        record: impl Fn(&[String]) -> anyhow::Result<()>,
    ) -> anyhow::Result<()> {
        let mut made: Vec<String> = held.iter().map(|held| digest(held)).collect();
        made.push(digest(&next));
        record(&made)?;
        self.bucket.put_conditional(path, next, mode).await?;
        record(&made[made.len() - 1..])
    }

    /// Removes every copy of an App by the name, once its machine is logged out.
    pub(super) async fn remove(&self, app: &str) -> anyhow::Result<()> {
        (self
            .bucket
            .delete_prefix(&format!("{MACHINES}/{app}"))
            .await)
            .with_context(|| format!("remove the sealed copy of App {app}'s machine"))?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn state(prefs: &Value) -> Vec<u8> {
        let encoded = |value: &str| STANDARD.encode(value);
        json!({
            "_machinekey": encoded("privkey:12"),
            "_current-profile": encoded("profile-ab"),
            "_profiles": encoded("{}"),
            "profile-ab": encoded(&prefs.to_string()),
            "profile-cd": encoded("{}"),
            "_serve/ab": encoded("{}"),
        })
        .to_string()
        .into_bytes()
    }

    #[test]
    fn an_identity_leaves_the_serve_config_and_raises_the_shields() {
        let prefs = json!({
            "Config": { "PrivateNodeKey": "privkey:34" },
            "ShieldsUp": false,
            "Hostname": "shop",
        });
        let identity = Identity::of(&state(&prefs), "shop").unwrap();
        let file: BTreeMap<String, String> =
            serde_json::from_slice(&identity.state_file()).unwrap();
        let keys: Vec<&str> = file.keys().map(String::as_str).collect();
        let kept = ["_current-profile", "_machinekey", "_profiles", "profile-ab"];
        assert_eq!(keys, kept);
        let copied = STANDARD.decode(&file["profile-ab"]).unwrap();
        let copied: Value = serde_json::from_slice(&copied).unwrap();
        assert_eq!(copied["ShieldsUp"], true);
        assert_eq!(copied["Hostname"], "shop");
        assert_eq!(copied["Config"], prefs["Config"]);
        // Raising or lowering them changes nothing in it.
        let mut raised = prefs;
        raised["ShieldsUp"] = json!(true);
        assert!(Identity::of(&state(&raised), "shop").unwrap() == identity);
    }

    #[test]
    fn a_state_without_a_plain_login_is_refused_without_quoting_it() {
        let logged_out = json!({ "Config": { "PrivateNodeKey": "privkey:000" } });
        for state in [
            b"{}".to_vec(),
            br#"{"key":["sekrit"]}"#.to_vec(),
            b"sekrit".to_vec(),
            state(&logged_out),
            state(&json!({ "Hostname": "sekrit" })),
        ] {
            let error = match Identity::of(&state, "shop") {
                Ok(_) => panic!("accepted"),
                Err(error) => format!("{error:#}"),
            };
            assert!(!error.contains("sekrit"), "{error}");
        }
    }
}
