//! The State service: Alchemy's stack state, kept in the bucket under
//! `_organism/` (ADR 0006), and the Stack lease that lets exactly one deploy
//! of a stack and stage change that state at a time.
//!
//! Every stack, stage and resource FQN is one percent-encoded path segment:
//!
//! - `_organism/state/{stack}/{stage}/resources/{fqn}.json`: a resource's state
//! - `_organism/state/{stack}/{stage}/output.json`: the stack's output
//! - `_organism/stack-leases/{stack}/{stage}.json`: the Stack lease
//!
//! Current State objects carry a fresh nonce on every conditional write,
//! including logical deletion. Legacy raw JSON objects are read unchanged and
//! converted lazily on their next mutation. Resource tombstones are not
//! reclaimed by individual deletion: removing one would let an abandoned
//! conditional create land after deletion. Bulk deletion is fenced separately.
//!
//! A Stack lease names a TTL and an expiry, and runs out on its own unless
//! its holder renews it. While organismd holds the Bucket lease it is the
//! bucket's only writer, so once it has read a stage's lease from the bucket
//! its own view of it is authoritative, and it checks Stack leases itself.
//! Taking, renewing and releasing one stage's lease are serialized with each
//! other and nothing else, and a state write never holds them up: it checks
//! the lease its caller presents, then watches that lease while it runs,
//! following renewals, and is abandoned the moment the lease expires, is
//! released, or changes hands. Only a whole-stack delete excludes the
//! stack's stage writes and lease acquisitions. Lease records and resource state are written with
//! conditional writes, so a write that races something else writing the
//! same object fails instead of overwriting it. Fresh nonces prevent the
//! same JSON value from restoring an earlier ETag.

use std::collections::HashMap;
use std::io::Read as _;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use anyhow::Context as _;
use futures::{StreamExt as _, TryStreamExt as _};
use object_store::path::Path;
use object_store::{
    ObjectStore, ObjectStoreExt as _, PutMode, PutOptions, PutPayload, UpdateVersion,
};
use percent_encoding::percent_decode_str;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use sha2::{Digest as _, Sha256};
use tokio::sync::{RwLock, watch};

use crate::api::same_secret;
use crate::app::ManagedBy;
use crate::bucket::Bucket;
use crate::lease::{self, now_ms};
use crate::supervisor::Error;

const STATE: &str = "_organism/state";
const LEASES: &str = "_organism/stack-leases";
/// Reserved internal envelope key; existing raw JSON is otherwise read as-is.
const ENVELOPE: &str = "_organismStateV1";

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct StateGeneration {
    nonce: String,
    #[serde(default)]
    deleted: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    value: Option<Value>,
}

/// The version of Alchemy's state store contract this service implements
/// (`STATE_STORE_VERSION` in Alchemy 2.0.0-beta.79), which `getVersion`
/// reports.
pub const STATE_STORE_VERSION: u32 = 5;

/// How long a Stack lease lasts when its taker names no TTL.
pub const DEFAULT_TTL: Duration = Duration::from_secs(60);
/// The longest TTL a Stack lease may have, so a crashed deploy never blocks
/// its stack and stage for long.
pub const MAX_TTL: Duration = Duration::from_secs(3600);

/// How many resources [`Stacks::replaced`] reads at once.
const READ_CONCURRENCY: usize = 16;

/// A Stack lease as it is stored.
#[derive(Clone, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
struct LeaseRecord {
    /// SHA-256 of the lease's token, hex; the token itself never touches the
    /// bucket.
    token: String,
    holder: String,
    ttl_seconds: u64,
    /// Milliseconds since the Unix epoch.
    expires_at: u64,
}

impl LeaseRecord {
    /// How long the lease has left, or `None` once it has expired.
    fn remaining(&self) -> Option<Duration> {
        let remaining = self.expires_at.saturating_sub(now_ms());
        (remaining > 0).then(|| Duration::from_millis(remaining))
    }

    /// Whether `digest` is this lease's token digest.
    fn names(&self, digest: &str) -> bool {
        same_secret(self.token.as_bytes(), digest.as_bytes())
    }
}

/// organismd's view of one stage's Stack lease.
#[derive(Clone)]
enum Known {
    /// Not read from the bucket yet, or its last write lost a race, so the
    /// bucket must be read again.
    Unloaded,
    Absent,
    /// The lease record and its version; possibly expired.
    Held(LeaseRecord, UpdateVersion),
}

/// One stage's Stack lease.
struct StageLease {
    /// Serializes taking, renewing and releasing the lease, and loading it.
    transition: tokio::sync::Mutex<()>,
    known: watch::Sender<Known>,
}

/// A Stack lease as its holder sees it.
#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Grant {
    pub token: String,
    pub holder: String,
    pub ttl_seconds: u64,
    pub expires_at: u64,
}

pub struct Stacks {
    /// Fenced by the Bucket lease; every write runs under its fence.
    bucket: Bucket,
    leases: Mutex<HashMap<(String, String), Arc<StageLease>>>,
    /// Per stack: held shared by its stage writes and lease acquisitions,
    /// and exclusively by a whole-stack delete through its lease scan and
    /// deletion.
    gates: Mutex<HashMap<String, Arc<RwLock<()>>>>,
}

impl Stacks {
    pub fn new(bucket: Bucket) -> Self {
        Self {
            bucket,
            leases: Mutex::default(),
            gates: Mutex::default(),
        }
    }

    pub async fn stacks(&self) -> Result<Vec<String>, Error> {
        let names = self.children(&Path::from(STATE)).await?;
        let live: Vec<_> = futures::stream::iter(names)
            .map(|stack| async move {
                Ok::<_, Error>((!self.stages(&stack).await?.is_empty()).then_some(stack))
            })
            .buffered(READ_CONCURRENCY)
            .try_collect()
            .await?;
        Ok(live.into_iter().flatten().collect())
    }

    pub async fn stages(&self, stack: &str) -> Result<Vec<String>, Error> {
        valid("stack", stack)?;
        let names = self.children(&Path::from(STATE).join(stack)).await?;
        let live: Vec<_> = futures::stream::iter(names)
            .map(|stage| async move {
                let has_output = self.output(stack, &stage).await?.is_some();
                let has_resources = !self.list(stack, &stage).await?.is_empty();
                Ok::<_, Error>((has_output || has_resources).then_some(stage))
            })
            .buffered(READ_CONCURRENCY)
            .try_collect()
            .await?;
        Ok(live.into_iter().flatten().collect())
    }

    /// The FQN of every resource in the stage.
    pub async fn list(&self, stack: &str, stage: &str) -> Result<Vec<String>, Error> {
        let prefix = resources(stack, stage)?;
        let listed: Vec<_> = self
            .bucket
            .store()
            .list(Some(&prefix))
            .try_collect()
            .await
            .context("list the stage's resources")
            .map_err(Error::Internal)?;
        let live: Vec<_> = futures::stream::iter(listed)
            .map(|meta| async move {
                let name = meta
                    .location
                    .filename()
                    .and_then(|name| name.strip_suffix(".json"));
                let Some(name) = name else { return Ok(None) };
                let value = self.read(&meta.location).await?;
                Ok::<_, Error>(value.map(|_| name.to_string()))
            })
            .buffered(READ_CONCURRENCY)
            .try_collect()
            .await?;
        live.into_iter()
            .flatten()
            .map(|name| decode(&name))
            .collect()
    }

    /// The resource's state, or `None` when there is none.
    pub async fn get(&self, stack: &str, stage: &str, fqn: &str) -> Result<Option<Value>, Error> {
        self.read(&resource(stack, stage, fqn)?).await
    }

    /// Every resource of the stage still in replacement cleanup.
    pub async fn replaced(&self, stack: &str, stage: &str) -> Result<Vec<Value>, Error> {
        let fqns = self.list(stack, stage).await?;
        let states: Vec<_> = futures::stream::iter(fqns)
            .map(|fqn| async move { self.get(stack, stage, &fqn).await })
            .buffered(READ_CONCURRENCY)
            .try_collect()
            .await?;
        Ok(states
            .into_iter()
            .flatten()
            .filter(|state| state.get("status").and_then(Value::as_str) == Some("replaced"))
            .collect())
    }

    pub async fn set(
        &self,
        stack: &str,
        stage: &str,
        fqn: &str,
        token: Option<&str>,
        value: &Value,
    ) -> Result<(), Error> {
        let path = resource(stack, stage, fqn)?;
        self.write(stack, stage, token, self.put_state(&path, Some(value)))
            .await
    }

    pub async fn delete(
        &self,
        stack: &str,
        stage: &str,
        fqn: &str,
        token: Option<&str>,
    ) -> Result<(), Error> {
        let path = resource(stack, stage, fqn)?;
        self.write(stack, stage, token, self.put_state(&path, None))
            .await
    }

    /// The stack's output at the stage, or `None` when it has none.
    pub async fn output(&self, stack: &str, stage: &str) -> Result<Option<Value>, Error> {
        self.read(&output(stack, stage)?).await
    }

    pub async fn set_output(
        &self,
        stack: &str,
        stage: &str,
        token: Option<&str>,
        value: &Value,
    ) -> Result<(), Error> {
        let path = output(stack, stage)?;
        self.write(stack, stage, token, self.put_state(&path, Some(value)))
            .await
    }

    /// Deletes a stage's state, which needs its Stack lease. Deleting a whole
    /// stack needs `token` to name the live lease of one of its stages, and
    /// is refused while anyone else leases any of them; the stack's stage
    /// writes and lease acquisitions wait until it is done, and it is
    /// abandoned if the caller's lease runs out first.
    pub async fn delete_stack(
        &self,
        stack: &str,
        stage: Option<&str>,
        token: Option<&str>,
    ) -> Result<(), Error> {
        if let Some(stage) = stage {
            let prefix = stage_path(stack, stage)?;
            return self
                .write(stack, stage, token, self.bucket.delete_under(&prefix))
                .await
                .map(|_| ());
        }
        valid("stack", stack)?;
        let Some(token) = token else {
            return Err(Error::Conflict(format!(
                "deleting stack {stack} needs the Stack lease of one of its stages; no Stack lease token was presented"
            )));
        };
        let token = digest(token);
        let gate = self.gate(stack);
        let _exclusive = gate.write().await;
        let records: Vec<_> = self
            .bucket
            .store()
            .list(Some(&Path::from(LEASES).join(stack)))
            .try_collect()
            .await
            .context("list the stack's leases")
            .map_err(Error::Internal)?;
        let mut mine = None;
        for meta in records {
            let Some(stage) = meta
                .location
                .filename()
                .and_then(|name| name.strip_suffix(".json"))
            else {
                continue;
            };
            let stage = decode(stage)?;
            let lease = self.stage_lease(stack, &stage);
            let Known::Held(record, _) = self.known(&lease, stack, &stage).await? else {
                continue;
            };
            let Some(remaining) = record.remaining() else {
                continue;
            };
            if !record.names(&token) {
                return Err(held_by(stack, &stage, &record, remaining));
            }
            mine = Some(lease);
        }
        let Some(mine) = mine else {
            return Err(Error::Conflict(format!(
                "deleting stack {stack} needs the Stack lease of one of its stages, and the presented token names none that is live"
            )));
        };
        let prefix = Path::from(STATE).join(stack);
        let deleted = tokio::select! {
            biased;
            () = lost(mine.known.subscribe(), &token) => {
                return Err(Error::Conflict(format!(
                    "the Stack lease presented for deleting stack {stack} ran out before the delete finished; renew it more often"
                )));
            }
            deleted = self.bucket.delete_under(&prefix) => deleted,
        };
        deleted
            .with_context(|| format!("delete stack {stack}"))
            .map_err(Error::Internal)?;
        Ok(())
    }

    /// Takes the Stack lease, or refuses at once while another deploy holds
    /// it. A whole-stack delete in progress holds it off until it is done.
    pub async fn acquire(
        &self,
        stack: &str,
        stage: &str,
        ttl: Duration,
        holder: String,
    ) -> Result<Grant, Error> {
        let path = lease_path(stack, stage)?;
        let ttl_seconds = ttl.as_secs();
        if !(1..=MAX_TTL.as_secs()).contains(&ttl_seconds) {
            return Err(Error::Invalid(format!(
                "ttlSeconds: must be between 1 and {}",
                MAX_TTL.as_secs()
            )));
        }
        let lease = self.stage_lease(stack, stage);
        let live = |known: &Known| match known {
            Known::Held(record, _) => record.remaining().map(|left| (record.clone(), left)),
            _ => None,
        };
        // Refuses without waiting on another transition of the lease, or on
        // a whole-stack delete.
        if let Some((record, remaining)) = live(&lease.known.borrow()) {
            return Err(held_by(stack, stage, &record, remaining));
        }
        // A whole-stack delete scans the stack's leases and then deletes its
        // state, so no lease may be taken in between, or its new holder would
        // read state that is about to vanish.
        let gate = self.gate(stack);
        let _shared = gate.read().await;
        let _transition = lease.transition.lock().await;
        let known = self.load(&lease, &path).await?;
        if let Some((record, remaining)) = live(&known) {
            return Err(held_by(stack, stage, &record, remaining));
        }
        let mode = match known {
            Known::Held(_, version) => PutMode::Update(version),
            _ => PutMode::Create,
        };
        let token = new_token().map_err(Error::Internal)?;
        let record = LeaseRecord {
            token: digest(&token),
            holder,
            ttl_seconds,
            expires_at: now_ms() + ttl.as_millis() as u64,
        };
        self.write_lease(&lease, stack, stage, &path, record.clone(), mode)
            .await?;
        Ok(grant(token, record))
    }

    /// Pushes the lease's expiry a full TTL out. Refused once it has expired.
    /// It never waits on state writes, which follow the new expiry.
    pub async fn renew(
        &self,
        stack: &str,
        stage: &str,
        token: Option<&str>,
    ) -> Result<Grant, Error> {
        let path = lease_path(stack, stage)?;
        let lease = self.stage_lease(stack, stage);
        let _transition = lease.transition.lock().await;
        let known = self.load(&lease, &path).await?;
        let (record, version, _) = held(stack, stage, &known, token)?;
        let record = LeaseRecord {
            expires_at: now_ms() + record.ttl_seconds * 1000,
            ..record
        };
        self.write_lease(
            &lease,
            stack,
            stage,
            &path,
            record.clone(),
            PutMode::Update(version),
        )
        .await?;
        let token = token.expect("a held lease was presented").to_string();
        Ok(grant(token, record))
    }

    /// Hands the lease back, so the next deploy can take it at once. State
    /// writes still in flight under it are abandoned.
    pub async fn release(
        &self,
        stack: &str,
        stage: &str,
        token: Option<&str>,
    ) -> Result<(), Error> {
        let path = lease_path(stack, stage)?;
        let lease = self.stage_lease(stack, stage);
        let _transition = lease.transition.lock().await;
        let known = self.load(&lease, &path).await?;
        held(stack, stage, &known, token)?;
        // Nothing else changes the lease while its transition is held.
        let removed = self.remove(&path).await;
        lease.known.send_replace(match removed {
            Ok(()) => Known::Absent,
            Err(_) => Known::Unloaded,
        });
        removed.map_err(Error::Internal)
    }

    /// Runs `work` only if `token` names the stage's live Stack lease, as
    /// organismd's own view of it has it, and abandons it the moment that
    /// lease stops being live: it expires, is released, or changes hands.
    /// Renewals push that moment out. `what` names the work in the refusal.
    pub async fn fenced<T>(
        &self,
        stack: &str,
        stage: &str,
        token: Option<&str>,
        what: &str,
        work: impl Future<Output = Result<T, Error>>,
    ) -> Result<T, Error> {
        lease_path(stack, stage)?;
        let lease = self.stage_lease(stack, stage);
        let known = self.known(&lease, stack, stage).await?;
        held(stack, stage, &known, token)?;
        let token = digest(token.expect("a held lease was presented"));
        tokio::select! {
            biased;
            () = lost(lease.known.subscribe(), &token) => Err(Error::Conflict(format!(
                "the Stack lease of stack {stack} stage {stage} ran out before {what}; renew it more often"
            ))),
            done = work => done,
        }
    }

    /// Runs a state write for the stage under its Stack lease, as
    /// [`Stacks::fenced`] does.
    async fn write<T>(
        &self,
        stack: &str,
        stage: &str,
        token: Option<&str>,
        write: impl Future<Output = anyhow::Result<T>>,
    ) -> Result<T, Error> {
        lease_path(stack, stage)?;
        let gate = self.gate(stack);
        let _shared = gate.read().await;
        let write = async {
            write.await.map_err(|error| match conflict(&error) {
                true => Error::Conflict(format!(
                    "the state of stack {stack} stage {stage} changed while it was being written; try again"
                )),
                false => Error::Internal(error),
            })
        };
        self.fenced(stack, stage, token, "the write landed", write)
            .await
    }

    fn stage_lease(&self, stack: &str, stage: &str) -> Arc<StageLease> {
        let mut leases = self.leases.lock().expect("the lease map is never poisoned");
        leases
            .entry((stack.to_string(), stage.to_string()))
            .or_insert_with(|| {
                Arc::new(StageLease {
                    transition: tokio::sync::Mutex::new(()),
                    known: watch::Sender::new(Known::Unloaded),
                })
            })
            .clone()
    }

    fn gate(&self, stack: &str) -> Arc<RwLock<()>> {
        let mut gates = self.gates.lock().expect("the gate map is never poisoned");
        gates.entry(stack.to_string()).or_default().clone()
    }

    /// organismd's view of the stage's lease, read from the bucket the first
    /// time.
    async fn known(&self, lease: &StageLease, stack: &str, stage: &str) -> Result<Known, Error> {
        let known = lease.known.borrow().clone();
        if !matches!(known, Known::Unloaded) {
            return Ok(known);
        }
        let _transition = lease.transition.lock().await;
        self.load(lease, &lease_path(stack, stage)?).await
    }

    /// Like [`Stacks::known`], for a caller already holding the transition.
    async fn load(&self, lease: &StageLease, path: &Path) -> Result<Known, Error> {
        let known = lease.known.borrow().clone();
        if !matches!(known, Known::Unloaded) {
            return Ok(known);
        }
        let known = self.read_lease(path).await?;
        lease.known.send_replace(known.clone());
        Ok(known)
    }

    /// The lease at `path` with its version. An unreadable lease can't name a
    /// live holder, so it reads as expired.
    async fn read_lease(&self, path: &Path) -> Result<Known, Error> {
        let result = match self.bucket.store().get(path).await {
            Err(object_store::Error::NotFound { .. }) => return Ok(Known::Absent),
            result => result
                .context("read the Stack lease")
                .map_err(Error::Internal)?,
        };
        let version = UpdateVersion {
            e_tag: result.meta.e_tag.clone(),
            version: result.meta.version.clone(),
        };
        let body = result
            .bytes()
            .await
            .context("read the Stack lease")
            .map_err(Error::Internal)?;
        let record = serde_json::from_slice(&body).unwrap_or(LeaseRecord {
            token: String::new(),
            holder: String::new(),
            ttl_seconds: 0,
            expires_at: 0,
        });
        Ok(Known::Held(record, version))
    }

    /// Writes the lease record and makes it organismd's view of the lease.
    async fn write_lease(
        &self,
        lease: &StageLease,
        stack: &str,
        stage: &str,
        path: &Path,
        record: LeaseRecord,
        mode: PutMode,
    ) -> Result<(), Error> {
        let body = serde_json::to_vec(&record).expect("a lease record serializes");
        let options = PutOptions {
            mode,
            ..PutOptions::default()
        };
        let written = lease::guard(self.bucket.fence(), async {
            let written = self
                .bucket
                .store()
                .put_opts(path, PutPayload::from(body), options)
                .await?;
            Ok(written)
        })
        .await;
        match written {
            Ok(written) => {
                let version = UpdateVersion {
                    e_tag: written.e_tag,
                    version: written.version,
                };
                lease.known.send_replace(Known::Held(record, version));
                Ok(())
            }
            Err(error) => {
                // Whatever landed, the bucket is the only one who knows now.
                lease.known.send_replace(Known::Unloaded);
                Err(match conflict(&error) {
                    true => Error::Conflict(format!(
                        "another deploy took the Stack lease of stack {stack} stage {stage} first"
                    )),
                    false => Error::Internal(error.context("write the Stack lease")),
                })
            }
        }
    }

    /// Writes a new durable generation only if the previous one is still
    /// current, including when deleting a missing resource. Neither a
    /// tombstone nor a live value is ever written twice with the same bytes.
    async fn put_state(&self, path: &Path, value: Option<&Value>) -> anyhow::Result<()> {
        let generation = StateGeneration {
            nonce: new_token()?,
            deleted: value.is_none(),
            value: value.cloned(),
        };
        let mut envelope = serde_json::Map::new();
        envelope.insert(ENVELOPE.to_string(), serde_json::to_value(generation)?);
        let body = serde_json::to_vec(&envelope).context("encode the state generation")?;
        let store = self.bucket.store();
        let mode = match store.head(path).await {
            Ok(meta) => PutMode::Update(UpdateVersion {
                e_tag: meta.e_tag,
                version: meta.version,
            }),
            Err(object_store::Error::NotFound { .. }) => PutMode::Create,
            Err(error) => return Err(error.into()),
        };
        let options = PutOptions {
            mode,
            ..PutOptions::default()
        };
        lease::guard(self.bucket.fence(), async {
            store
                .put_opts(path, PutPayload::from(body), options)
                .await?;
            Ok(())
        })
        .await
    }

    async fn remove(&self, path: &Path) -> anyhow::Result<()> {
        lease::guard(self.bucket.fence(), async {
            match self.bucket.store().delete(path).await {
                Err(error) if !matches!(error, object_store::Error::NotFound { .. }) => {
                    Err(error.into())
                }
                _ => Ok(()),
            }
        })
        .await
    }

    async fn read(&self, path: &Path) -> Result<Option<Value>, Error> {
        let Some(body) = self.bucket.get_path(path).await.map_err(Error::Internal)? else {
            return Ok(None);
        };
        let value: Value = serde_json::from_slice(&body)
            .with_context(|| format!("parse {path}"))
            .map_err(Error::Internal)?;
        let Some(generation) = value
            .as_object()
            .filter(|object| object.len() == 1)
            .and_then(|object| object.get(ENVELOPE))
        else {
            return Ok(Some(value));
        };
        let generation: StateGeneration = serde_json::from_value(generation.clone())
            .with_context(|| format!("parse the state generation at {path}"))
            .map_err(Error::Internal)?;
        Ok(if generation.deleted {
            None
        } else {
            generation.value
        })
    }

    /// The decoded names of the segments directly under `prefix`.
    async fn children(&self, prefix: &Path) -> Result<Vec<String>, Error> {
        let listed = self
            .bucket
            .store()
            .list_with_delimiter(Some(prefix))
            .await
            .context("list the state")
            .map_err(Error::Internal)?;
        listed
            .common_prefixes
            .iter()
            .filter_map(|path| path.filename())
            .map(decode)
            .collect()
    }
}

/// The Stack lease a request that changes an App presents, and the stack
/// and stage it belongs to. A request presenting one is refused once the
/// lease is no longer live, so a deploy that lost its lease can't race the
/// deploy that took it next.
#[derive(Clone)]
pub struct Claim {
    stacks: Arc<Stacks>,
    pub managed_by: ManagedBy,
    token: String,
}

impl Claim {
    pub fn new(stacks: Arc<Stacks>, managed_by: ManagedBy, token: String) -> Result<Self, Error> {
        lease_path(&managed_by.stack, &managed_by.stage)?;
        Ok(Self {
            stacks,
            managed_by,
            token,
        })
    }

    /// Refuses unless the lease is live.
    pub async fn check(&self) -> Result<(), Error> {
        self.fence("", async { Ok(()) }).await
    }

    /// Runs `work` only while the lease is live, abandoning it, and dropping
    /// whatever it runs, the moment the lease stops being live.
    pub async fn fence<T>(
        &self,
        what: &str,
        work: impl Future<Output = Result<T, Error>>,
    ) -> Result<T, Error> {
        let ManagedBy { stack, stage } = &self.managed_by;
        self.stacks
            .fenced(stack, stage, Some(&self.token), what, work)
            .await
    }

    /// Refuses unless the lease is live and belongs to the stack and stage
    /// that manage App `app`, when any do.
    pub async fn check_for(&self, app: &str, managed_by: Option<&ManagedBy>) -> Result<(), Error> {
        if let Some(managed_by) = managed_by
            && *managed_by != self.managed_by
        {
            return Err(Error::Conflict(format!(
                "App {app} is managed by stack {} stage {}, not by stack {} stage {} whose Stack lease was presented",
                managed_by.stack, managed_by.stage, self.managed_by.stack, self.managed_by.stage
            )));
        }
        self.check().await
    }
}

/// Runs [`Claim::check`] when a request presented a lease.
pub async fn check(claim: Option<&Claim>) -> Result<(), Error> {
    match claim {
        Some(claim) => claim.check().await,
        None => Ok(()),
    }
}

/// Runs `work` under [`Claim::fence`] when a request presented a lease, and
/// as it is otherwise.
pub async fn fence<T>(
    claim: Option<&Claim>,
    what: &str,
    work: impl Future<Output = Result<T, Error>>,
) -> Result<T, Error> {
    match claim {
        Some(claim) => claim.fence(what, work).await,
        None => work.await,
    }
}

/// Runs [`Claim::check_for`] when a request presented a lease.
pub async fn check_for(
    claim: Option<&Claim>,
    app: &str,
    managed_by: Option<&ManagedBy>,
) -> Result<(), Error> {
    match claim {
        Some(claim) => claim.check_for(app, managed_by).await,
        None => Ok(()),
    }
}

/// The live lease `token` names in `known`, its version, and how long it has
/// left.
fn held(
    stack: &str,
    stage: &str,
    known: &Known,
    token: Option<&str>,
) -> Result<(LeaseRecord, UpdateVersion, Duration), Error> {
    let refuse = |why: &str| {
        Error::Conflict(format!(
            "stack {stack} stage {stage}: {why}; take its Stack lease first"
        ))
    };
    let Some(token) = token else {
        return Err(refuse("no Stack lease token was presented"));
    };
    let Known::Held(record, version) = known else {
        return Err(refuse("nobody holds its Stack lease"));
    };
    if !record.names(&digest(token)) {
        return Err(match record.remaining() {
            Some(remaining) => held_by(stack, stage, record, remaining),
            None => refuse("the presented token is not its Stack lease's"),
        });
    }
    let Some(remaining) = record.remaining() else {
        return Err(refuse("its Stack lease expired"));
    };
    Ok((record.clone(), version.clone(), remaining))
}

/// Resolves once the lease whose token digest is `token` stops being live:
/// it expires, is released, or changes hands. Renewals push it out.
async fn lost(mut known: watch::Receiver<Known>, token: &str) {
    loop {
        let remaining = match &*known.borrow_and_update() {
            Known::Held(record, _) if record.names(token) => record.remaining(),
            _ => None,
        };
        let Some(remaining) = remaining else {
            return;
        };
        tokio::select! {
            () = tokio::time::sleep(remaining) => {}
            changed = known.changed() => {
                if changed.is_err() {
                    return;
                }
            }
        }
    }
}

fn grant(token: String, record: LeaseRecord) -> Grant {
    Grant {
        token,
        holder: record.holder,
        ttl_seconds: record.ttl_seconds,
        expires_at: record.expires_at,
    }
}

fn held_by(stack: &str, stage: &str, record: &LeaseRecord, remaining: Duration) -> Error {
    Error::Conflict(format!(
        "stack {stack} stage {stage} is being deployed by {}; its Stack lease expires in {:.1}s unless renewed",
        record.holder,
        remaining.as_secs_f64()
    ))
}

/// Whether a write failed because its object changed under it.
fn conflict(error: &anyhow::Error) -> bool {
    matches!(
        error.downcast_ref::<object_store::Error>(),
        Some(object_store::Error::Precondition { .. } | object_store::Error::AlreadyExists { .. })
    )
}

fn valid<'a>(what: &str, name: &'a str) -> Result<&'a str, Error> {
    match name.is_empty() {
        true => Err(Error::Invalid(format!("the {what} name must not be empty"))),
        false => Ok(name),
    }
}

fn stage_path(stack: &str, stage: &str) -> Result<Path, Error> {
    Ok(Path::from(STATE)
        .join(valid("stack", stack)?)
        .join(valid("stage", stage)?))
}

fn resources(stack: &str, stage: &str) -> Result<Path, Error> {
    Ok(stage_path(stack, stage)?.join("resources"))
}

fn resource(stack: &str, stage: &str, fqn: &str) -> Result<Path, Error> {
    valid("resource FQN", fqn)?;
    Ok(resources(stack, stage)?.join(format!("{fqn}.json")))
}

fn output(stack: &str, stage: &str) -> Result<Path, Error> {
    Ok(stage_path(stack, stage)?.join("output.json"))
}

fn lease_path(stack: &str, stage: &str) -> Result<Path, Error> {
    Ok(Path::from(LEASES)
        .join(valid("stack", stack)?)
        .join(format!("{}.json", valid("stage", stage)?)))
}

/// A path segment back to the name it encodes.
fn decode(segment: &str) -> Result<String, Error> {
    let name = percent_decode_str(segment)
        .decode_utf8()
        .with_context(|| format!("decode the state key segment {segment}"))
        .map_err(Error::Internal)?;
    Ok(name.into_owned())
}

fn digest(token: &str) -> String {
    Sha256::digest(token.as_bytes())
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect()
}

fn new_token() -> anyhow::Result<String> {
    let mut bytes = [0; 32];
    std::fs::File::open("/dev/urandom")
        .and_then(|mut random| random.read_exact(&mut bytes))
        .context("generate a fresh State or Stack lease nonce")?;
    Ok(bytes.iter().map(|byte| format!("{byte:02x}")).collect())
}
