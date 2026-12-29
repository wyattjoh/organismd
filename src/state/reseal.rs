//! The reseal pass (ADR 0017): State written before organismd sealed
//! Redacted values holds them in plaintext, in shadows, baselines and every
//! journal snapshot since. Once organismd holds the Bucket lease and has
//! restored its Apps, it rewrites each such object in place, one stack at a
//! time under that stack's gate, sealing every sensitive subtree. No key is
//! ever deleted, so the State service's fencing never meets an absent key.
//!
//! What the pass found is the rotation report: per stack and stage, the
//! names of the secrets that sat in plaintext, with HMAC fingerprints of
//! their values under a key derived from the secrets identity (never the
//! values). A name leaves the report once the stage's accepted State no
//! longer holds any of its leaked values, which is what rotating it and
//! deploying does.

use std::collections::{BTreeMap, BTreeSet};
use std::sync::Mutex;

use anyhow::Context as _;
use futures::TryStreamExt as _;
use object_store::path::Path;
use object_store::{ObjectStore, PutMode};
use serde::{Deserialize, Serialize};
use serde_json::Value;

use super::seal::{self, Found};
use super::{
    BASELINES, GENERATION_MAGIC, JOURNAL, STATE, Stacks, StateGeneration, StateSnapshot,
    StateValue, decode, journal_path, scope, state_key,
};
use crate::app::ManagedBy;
use crate::bucket;
use crate::secrets::Sealer;
use crate::supervisor::Error;

fn anyhow_of(error: Error) -> anyhow::Error {
    match error {
        Error::Internal(error) => error,
        Error::Invalid(message)
        | Error::Unauthorized(message)
        | Error::NotFound(message)
        | Error::Conflict(message)
        | Error::Forbidden(message) => {
            anyhow::anyhow!(message)
        }
    }
}

/// Written once a pass leaves nothing to seal; a later start skips the pass
/// while its version is current.
pub const MARKER: &str = "_organism/state-reseal.json";
/// The rotation report.
pub const REPORT: &str = "_organism/state-reseal-report.json";
const PASS_VERSION: u64 = 1;
/// What the fingerprint key is derived for.
const FINGERPRINTS: &[u8] = b"organism state reseal fingerprints v1";

/// Where the pass stands.
#[derive(Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub enum Phase {
    /// Not started yet: organismd is restoring its Apps.
    Pending,
    Running,
    Done,
    /// The pass failed; the next start runs it again.
    Error,
    /// No secrets identity, so nothing can be sealed.
    Unavailable,
}

/// The pass and its report, as `GET /status` reports them under
/// `stateReseal`: never a value, only names.
#[derive(Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ResealView {
    pub state: Phase,
    /// Objects this process rewrote.
    pub resealed: u64,
    /// Objects the pass couldn't parse and left alone.
    pub unreadable: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
    /// The stacks and stages whose secrets sat in plaintext, and still do in
    /// backups taken before the pass.
    pub rotate: Vec<RotateView>,
}

#[derive(Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct RotateView {
    pub stack: String,
    pub stage: String,
    /// The Apps that stack and stage manage, which the Supervisor fills in.
    pub apps: Vec<String>,
    /// The names of the secrets to rotate.
    pub secrets: Vec<String>,
}

/// The report as stored.
#[derive(Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct Report {
    version: u64,
    #[serde(default)]
    unreadable: u64,
    #[serde(default)]
    rotate: Vec<Rotate>,
}

#[derive(Serialize, Deserialize)]
struct Rotate {
    stack: String,
    stage: String,
    /// Each secret's name, and the fingerprints of the values it leaked.
    secrets: BTreeMap<String, BTreeSet<String>>,
}

#[derive(Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct Marker {
    version: u64,
    completed_at: u64,
}

struct Progress {
    phase: Phase,
    resealed: u64,
    error: Option<String>,
    report: Report,
}

/// The pass's progress and the report, shared with status.
pub struct Reseal {
    /// The fingerprint key; `None` without a secrets identity.
    key: Option<[u8; 32]>,
    progress: Mutex<Progress>,
    /// Serializes writing the report, so the last write holds the latest.
    writing: tokio::sync::Mutex<()>,
}

impl Reseal {
    pub fn new(sealer: Option<&Sealer>) -> Self {
        Self {
            key: sealer.map(|sealer| sealer.derive(FINGERPRINTS)),
            progress: Mutex::new(Progress {
                phase: match sealer {
                    Some(_) => Phase::Pending,
                    None => Phase::Unavailable,
                },
                resealed: 0,
                error: None,
                report: Report::default(),
            }),
            writing: tokio::sync::Mutex::default(),
        }
    }

    pub fn view(&self) -> ResealView {
        let progress = self
            .progress
            .lock()
            .expect("the reseal progress is never poisoned");
        ResealView {
            state: progress.phase,
            resealed: progress.resealed,
            unreadable: progress.report.unreadable,
            error: progress.error.clone(),
            rotate: (progress.report.rotate.iter())
                .map(|rotate| RotateView {
                    stack: rotate.stack.clone(),
                    stage: rotate.stage.clone(),
                    apps: Vec::new(),
                    secrets: rotate.secrets.keys().cloned().collect(),
                })
                .collect(),
        }
    }

    fn update<T>(&self, change: impl FnOnce(&mut Progress) -> T) -> T {
        change(
            &mut self
                .progress
                .lock()
                .expect("the reseal progress is never poisoned"),
        )
    }

    fn fingerprint(&self, found: &Found) -> Option<String> {
        self.key
            .as_ref()
            .map(|key| Sealer::mac(key, found.value.as_bytes()))
    }

    /// Adds what a seal found in `stack`/`stage` to the report.
    fn record(&self, stack: &str, stage: &str, found: &[Found]) {
        if found.is_empty() {
            return;
        }
        let fingerprinted: Vec<_> = (found.iter())
            .filter_map(|found| Some((found.name.clone(), self.fingerprint(found)?)))
            .collect();
        self.update(|progress| {
            let rotate = &mut progress.report.rotate;
            let index = match (rotate.iter()).position(|r| r.stack == stack && r.stage == stage) {
                Some(index) => index,
                None => {
                    rotate.push(Rotate {
                        stack: stack.to_string(),
                        stage: stage.to_string(),
                        secrets: BTreeMap::new(),
                    });
                    rotate.len() - 1
                }
            };
            for (name, fingerprint) in fingerprinted {
                let name = if name.is_empty() {
                    "(unnamed)".to_string()
                } else {
                    name
                };
                rotate[index]
                    .secrets
                    .entry(name)
                    .or_default()
                    .insert(fingerprint);
            }
        });
    }

    fn reports(&self, stack: &str, stage: &str) -> bool {
        self.update(|progress| {
            (progress.report.rotate.iter()).any(|r| r.stack == stack && r.stage == stage)
        })
    }

    /// Drops every name of `stack`/`stage` none of whose leaked values is
    /// among `current`. Whether anything changed.
    fn clear(&self, stack: &str, stage: &str, current: &BTreeSet<String>) -> bool {
        self.update(|progress| {
            let rotate = &mut progress.report.rotate;
            let before: usize = rotate.iter().map(|r| r.secrets.len()).sum();
            for entry in rotate.iter_mut() {
                if entry.stack == stack && entry.stage == stage {
                    entry
                        .secrets
                        .retain(|_, leaked| leaked.iter().any(|fp| current.contains(fp)));
                }
            }
            rotate.retain(|entry| !entry.secrets.is_empty());
            before != rotate.iter().map(|r| r.secrets.len()).sum::<usize>()
        })
    }

    /// Writes the report as it stands now.
    async fn save(&self, stacks: &Stacks) -> anyhow::Result<()> {
        let _writing = self.writing.lock().await;
        let body = self.update(|progress| {
            progress.report.version = PASS_VERSION;
            serde_json::to_vec(&progress.report)
        })?;
        stacks
            .bucket
            .put(REPORT, body)
            .await
            .context("write the State reseal report")
    }

    async fn load(&self, stacks: &Stacks) -> anyhow::Result<()> {
        let Some(body) = stacks.bucket.get(REPORT).await? else {
            return Ok(());
        };
        let report: Report =
            serde_json::from_slice(&body).context("read the State reseal report")?;
        self.update(|progress| progress.report = report);
        Ok(())
    }
}

/// Logs one warning per stack and stage of `view`, naming its Apps from
/// `apps` and its secrets.
fn warn(view: &ResealView, apps: &[(String, ManagedBy)]) {
    for rotate in &view.rotate {
        let managed: Vec<_> = (apps.iter())
            .filter(|(_, by)| by.stack == rotate.stack && by.stage == rotate.stage)
            .map(|(app, _)| app.as_str())
            .collect();
        eprintln!(
            "organismd: State of stack {} stage {} (Apps: {}) held the secrets {} in plaintext before it was sealed; backups taken before then still do, so rotate them and deploy",
            rotate.stack,
            rotate.stage,
            match managed.is_empty() {
                true => "none".to_string(),
                false => managed.join(", "),
            },
            rotate.secrets.join(", "),
        );
    }
}

impl Stacks {
    /// Runs the reseal pass unless a current marker says it is done, then
    /// keeps its report for status. `apps` are the Registry's Apps and their
    /// managers, for the warnings it logs.
    pub async fn reseal(&self, apps: Vec<(String, ManagedBy)>) {
        let Some(sealer) = self.sealer.clone() else {
            return;
        };
        let reseal = &self.reseal;
        let finished = async {
            reseal.load(self).await?;
            if let Some(body) = self.bucket.get(MARKER).await?
                && serde_json::from_slice::<Marker>(&body)
                    .is_ok_and(|marker| marker.version >= PASS_VERSION)
            {
                return Ok(());
            }
            reseal.update(|progress| progress.phase = Phase::Running);
            self.reseal_all(&sealer).await?;
            reseal.save(self).await?;
            let marker = Marker {
                version: PASS_VERSION,
                completed_at: crate::lease::now_ms(),
            };
            self.bucket
                .put(MARKER, serde_json::to_vec(&marker)?)
                .await
                .context("write the State reseal marker")?;
            warn(&reseal.view(), &apps);
            anyhow::Ok(())
        }
        .await;
        reseal.update(|progress| match finished {
            Ok(()) => progress.phase = Phase::Done,
            Err(error) => {
                eprintln!("organismd: the State reseal failed: {error:#}");
                progress.phase = Phase::Error;
                progress.error = Some(format!("{error:#}"));
            }
        });
    }

    async fn reseal_all(&self, sealer: &Sealer) -> anyhow::Result<()> {
        let mut stacks = BTreeSet::new();
        for root in [STATE, BASELINES, JOURNAL] {
            stacks.extend(self.children(&Path::from(root)).await.map_err(anyhow_of)?);
        }
        for stack in stacks {
            let gate = self.gate(&stack);
            let _exclusive = gate.write().await;
            for root in [STATE, BASELINES, JOURNAL] {
                let listed: Vec<_> = self
                    .bucket
                    .store()
                    .list(Some(&Path::from(root).join(stack.as_str())))
                    .map_ok(|meta| meta.location)
                    .try_collect()
                    .await
                    .with_context(|| format!("list the State of stack {stack}"))?;
                for path in listed {
                    self.reseal_object(&stack, root, &path, sealer).await?;
                }
            }
            self.reseal.save(self).await?;
        }
        Ok(())
    }

    /// Rewrites the object at `path`, under `root`, with every sensitive
    /// subtree sealed, conditionally on the version it read.
    async fn reseal_object(
        &self,
        stack: &str,
        root: &str,
        path: &Path,
        sealer: &Sealer,
    ) -> anyhow::Result<()> {
        let stage = match path.parts().nth(3) {
            Some(stage) => decode(stage.as_ref()).map_err(anyhow_of)?,
            None => return Ok(()),
        };
        loop {
            let Some((body, version)) = self.bucket.get_versioned(path).await? else {
                return Ok(());
            };
            let mut found = Vec::new();
            let resealed = match resealed(root, path, &body, sealer, &mut found) {
                Ok(resealed) => resealed,
                Err(error) => {
                    eprintln!("organismd: the State reseal left {path} alone: {error:#}");
                    self.reseal
                        .update(|progress| progress.report.unreadable += 1);
                    return Ok(());
                }
            };
            let Some(resealed) = resealed else {
                return Ok(());
            };
            match (self.bucket)
                .put_conditional(path, resealed, PutMode::Update(version))
                .await
            {
                Ok(_) => {
                    self.reseal.record(stack, &stage, &found);
                    self.reseal.update(|progress| progress.resealed += 1);
                    return Ok(());
                }
                // A State write landed in between; read it again.
                Err(error) if bucket::lost_race(&error) => continue,
                Err(error) => return Err(error.context(format!("reseal {path}"))),
            }
        }
    }

    /// Clears what a commit of `stack`/`stage` rotated from the report,
    /// whose accepted snapshot is now `snapshot`. Never fails the commit.
    pub(super) async fn rotated(&self, stack: &str, stage: &str, snapshot: &StateSnapshot) {
        let Some(sealer) = &self.sealer else {
            return;
        };
        if !self.reseal.reports(stack, stage) {
            return;
        }
        let mut current = BTreeSet::new();
        let stage_root = journal_path(stack, stage, "");
        for (key, entry) in &snapshot.values {
            if entry.deleted {
                continue;
            }
            match seal::secrets(scope(&stage_root, key), &entry.value, sealer) {
                Ok(found) => current.extend(
                    found
                        .iter()
                        .filter_map(|found| self.reseal.fingerprint(found)),
                ),
                Err(error) => {
                    eprintln!(
                        "organismd: can't check State value {key} for rotated secrets: {error:#}"
                    );
                    return;
                }
            }
        }
        if self.reseal.clear(stack, stage, &current)
            && let Err(error) = self.reseal.save(self).await
        {
            eprintln!("organismd: {error:#}");
        }
    }
}

/// The object `body` at `path` with every sensitive subtree sealed, or
/// `None` when nothing needed sealing.
fn resealed(
    root: &str,
    path: &Path,
    body: &[u8],
    sealer: &Sealer,
    found: &mut Vec<Found>,
) -> anyhow::Result<Option<Vec<u8>>> {
    let key = state_key(path);
    let (sealed, bytes) = match root {
        STATE => match body.strip_prefix(GENERATION_MAGIC) {
            Some(encoded) => {
                let mut generation: StateGeneration =
                    serde_json::from_slice(encoded).context("parse a State generation")?;
                let sealed = seal::seal(scope(path, &key), &mut generation.value, sealer, found)?;
                let mut bytes = GENERATION_MAGIC.to_vec();
                bytes.extend(serde_json::to_vec(&generation)?);
                (sealed, bytes)
            }
            None => {
                let mut value: Value =
                    serde_json::from_slice(body).context("parse legacy State")?;
                let sealed = seal::seal(scope(path, &key), &mut value, sealer, found)?;
                (sealed, serde_json::to_vec(&value)?)
            }
        },
        BASELINES => {
            let mut baseline: StateValue =
                serde_json::from_slice(body).context("parse a State baseline")?;
            let sealed = seal::seal(scope(path, &key), &mut baseline.value, sealer, found)?;
            (sealed, serde_json::to_vec(&baseline)?)
        }
        _ => {
            let mut snapshot: StateSnapshot =
                serde_json::from_slice(body).context("parse a State snapshot")?;
            let mut sealed = 0;
            for (key, entry) in &mut snapshot.values {
                sealed += seal::seal(scope(path, key), &mut entry.value, sealer, found)?;
            }
            (sealed, serde_json::to_vec(&snapshot)?)
        }
    };
    Ok((sealed > 0).then_some(bytes))
}
