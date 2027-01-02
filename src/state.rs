//! The State service: Alchemy's stack state, kept in the bucket under
//! `_organism/` (ADR 0006), and the Stack lease that lets exactly one deploy
//! of a stack and stage change that state at a time.
//!
//! Every stack, stage and resource FQN is one percent-encoded path segment:
//!
//! - `_organism/state/{stack}/{stage}/...`: legacy State and shadow writes
//! - `_organism/state-baselines/{stack}/{stage}/...`: immutable legacy values
//! - `_organism/state-journal/{stack}/{stage}/{nonce}.json`: immutable stage snapshots
//! - `_organism/stack-leases/{stack}/{stage}.json`: the Stack lease and the
//!   accepted snapshot id, retained when the lease is released.
//!
//! A resource write records its baseline before any shadow write, then
//! creates an immutable snapshot and conditionally advances the Stack
//! lease's accepted root. Reads resolve that snapshot in constant bucket
//! requests, falling back to the baseline only for untouched legacy keys;
//! an abandoned shadow or unreferenced snapshot is never visible.
//! Stage tombstones clear the snapshot and disable legacy fallback. Bulk
//! deletion never physically removes shadows, baselines, snapshots or
//! retained lease roots: a late storage request must not regain authority
//! through an absent-key window.
//!
//! A Stack lease names a TTL and an expiry, and runs out on its own unless
//! its holder renews it. While organismd holds the Bucket lease it is the
//! bucket's only writer, so once it has read a stage's lease from the bucket
//! its own view of it is authoritative, and it checks Stack leases itself.
//! Taking, renewing and releasing one stage's lease are serialized with each
//! other and nothing else, and a state write never holds them up: it checks
//! the lease its caller presents, then watches that lease while it runs,
//! following renewals, and is abandoned the moment the lease expires, is
//! released, or changes hands. One stage's State commits take turns, so that
//! parallel writes don't redo each other's snapshots. Only a whole-stack
//! delete excludes the stack's stage writes and lease acquisitions. Lease
//! record transitions and State-root commits use conditional writes and fresh
//! nonces, so an old commit CAS cannot succeed again after lease handoff or
//! identical payloads.
//!
//! A lease records the stored API token that took it and ends with that
//! token: revoking the token ends the lease, and the lease never outlasts the
//! token's expiry (ADR 0016).
//!
//! Every sensitive subtree of a value (a Redacted value, a secret binding
//! item) is sealed with the secrets identity before any of these objects is
//! written, and opened before the API answers ([`seal`], ADR 0017); the
//! [`reseal`] pass seals State written before that, in place.

mod reseal;
pub mod seal;

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::hash::Hash;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use anyhow::Context as _;
use futures::{StreamExt as _, TryStreamExt as _};
use object_store::path::Path;
use object_store::{ObjectStore, ObjectStoreExt as _, PutMode, UpdateVersion};
use percent_encoding::percent_decode_str;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use tokio::sync::{RwLock, watch};

pub use self::reseal::{Reseal, ResealView};
use crate::access::{self, Scope, TokenRef, Validity};
use crate::app::ManagedBy;
use crate::bucket::{self, Bucket};
use crate::lease::now_ms;
use crate::secrets::{self, Sealer};
use crate::supervisor::Error;
use crate::token::{self, same_secret};

const STATE: &str = "_organism/state";
const LEASES: &str = "_organism/stack-leases";
const BASELINES: &str = "_organism/state-baselines";
const JOURNAL: &str = "_organism/state-journal";
const STAGE_TOMBSTONE: &str = "*";

/// Immutable materialized stage view. Only a root committed in the Stack
/// lease record makes it visible. Interrupted candidates remain unreferenced.
/// Missing entries in a cleared stage must not fall back to old shadow keys.
#[derive(Default, Serialize, Deserialize)]
struct StateSnapshot {
    values: BTreeMap<String, StateValue>,
    cleared: bool,
    /// Untouched raw resource keys may still need enumeration. Older
    /// snapshots without this field conservatively retain the fallback.
    #[serde(default = "legacy_resources_possible")]
    legacy_resources: bool,
}

fn legacy_resources_possible() -> bool {
    true
}

/// A snapshot entry or a baseline. JSON `null` is a stored value, distinct
/// from a logical deletion.
#[derive(Clone, Serialize, Deserialize)]
struct StateValue {
    deleted: bool,
    value: Value,
}

impl StateValue {
    /// `None` is a deletion.
    fn new(value: Option<Value>) -> Self {
        Self {
            deleted: value.is_none(),
            value: value.unwrap_or(Value::Null),
        }
    }

    fn into_value(self) -> Option<Value> {
        (!self.deleted).then_some(self.value)
    }
}

/// Not valid JSON: no legacy JSON value can be mistaken for this format.
const GENERATION_MAGIC: &[u8] = b"ORGANISM_STATE_V1\n";

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct StateGeneration {
    nonce: String,
    #[serde(default)]
    deleted: bool,
    value: Value,
}

/// The version of Alchemy's state store contract this service implements
/// (`STATE_STORE_VERSION` in Alchemy 2.0.0-beta.81), which `getVersion`
/// reports.
pub const STATE_STORE_VERSION: u32 = 5;

/// How long a Stack lease lasts when its taker names no TTL.
pub const DEFAULT_TTL: Duration = Duration::from_secs(60);
/// The longest TTL a Stack lease may have, so a crashed deploy never blocks
/// its stack and stage for long.
pub const MAX_TTL: Duration = Duration::from_secs(3600);

/// How many bytes the name of a Stack lease's holder may take.
pub const MAX_HOLDER: usize = 256;

/// How many stages a stack listing checks at once.
const READ_CONCURRENCY: usize = 16;

/// How long a State commit may keep the other commits of its stage waiting: far
/// longer than one takes, and short enough that a bucket request without an
/// answer doesn't hold them all up.
const COMMIT_TURN: Duration = Duration::from_secs(5);

/// A Stack lease as it is stored.
#[derive(Clone, Default, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
struct LeaseRecord {
    /// SHA-256 of the lease's token, hex; the token itself never touches the
    /// bucket.
    token: String,
    holder: String,
    ttl_seconds: u64,
    /// Milliseconds since the Unix epoch.
    expires_at: u64,
    /// The stored API token that took the lease, whose end is the lease's.
    /// `None` when none did, and in a lease from before leases recorded it
    /// until its next renewal.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    api_token: Option<TokenRef>,
    /// Id of the accepted, immutable per-stage snapshot. Preserved
    /// across release and reacquisition, including daemon restart.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    state_root: Option<String>,
    /// Forces every lease transition to a distinct ETag, even at the same ms.
    #[serde(default)]
    nonce: String,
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

/// When a lease of `ttl_seconds` taken or renewed now runs out: never after
/// the API token that took it.
fn lease_expiry(ttl_seconds: u64, api_token: Option<&TokenRef>) -> u64 {
    let full = now_ms() + ttl_seconds * 1000;
    api_token
        .and_then(|token| token.expires_at)
        .map_or(full, |expires| expires.min(full))
}

/// What a request to a stage presents: its Stack lease's token, if any, and
/// how long the request's own access lasts.
#[derive(Clone)]
pub struct Presented {
    pub lease: Option<String>,
    pub validity: Validity,
}

impl Presented {
    fn lease(&self) -> Option<&str> {
        self.lease.as_deref()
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
    /// Lets one State commit at a time read the accepted snapshot and replace
    /// it, for at most [`COMMIT_TURN`], or parallel writes would each redo the
    /// snapshots of the others. It only saves work: the CAS keeps commits
    /// apart. Nothing that takes, renews, releases or fences the lease waits
    /// on it.
    commit: tokio::sync::Mutex<()>,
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
    /// Seals Redacted values before they are stored; `None` without a
    /// secrets identity, when a write carrying one is refused.
    sealer: Option<Sealer>,
    /// The reseal pass's progress and rotation report.
    reseal: Arc<Reseal>,
    leases: Mutex<InUse<(String, String), StageLease>>,
    /// Per stack: held shared by its stage writes and lease acquisitions,
    /// and exclusively by a whole-stack delete through its lease scan and
    /// deletion.
    gates: Mutex<InUse<String, RwLock<()>>>,
}

/// How many entries an [`InUse`] holds before it first looks for some to drop.
const SWEEP: usize = 64;

/// What requests naming the same key share, made on its first use. One that
/// no request holds and that holds nothing itself is dropped again, or each
/// stack and stage ever named would stay in memory: the bucket has it all.
struct InUse<K, V> {
    entries: HashMap<K, Arc<V>>,
    /// How many entries to reach before looking for some to drop.
    sweep_at: usize,
}

impl<K, V> Default for InUse<K, V> {
    fn default() -> Self {
        Self {
            entries: HashMap::new(),
            sweep_at: SWEEP,
        }
    }
}

impl<K: Eq + Hash, V> InUse<K, V> {
    /// The entry of `key`, else a new one of `make`. `keep` tells which
    /// entries stay though no request holds them.
    fn get(&mut self, key: K, make: impl FnOnce() -> V, keep: impl Fn(&V) -> bool) -> Arc<V> {
        if !self.entries.contains_key(&key) && self.entries.len() >= self.sweep_at {
            // Requests take their hold here, under the map's lock, so an
            // entry nothing else holds can't gain one meanwhile.
            self.entries
                .retain(|_, entry| Arc::strong_count(entry) > 1 || keep(entry));
            self.sweep_at = SWEEP.max(self.entries.len() * 2);
        }
        self.entries
            .entry(key)
            .or_insert_with(|| Arc::new(make()))
            .clone()
    }
}

impl Stacks {
    pub fn new(bucket: Bucket, sealer: Option<Sealer>) -> Self {
        Self {
            bucket,
            reseal: Arc::new(Reseal::new(sealer.as_ref())),
            sealer,
            leases: Mutex::default(),
            gates: Mutex::default(),
        }
    }

    /// The reseal pass's progress and report, for status.
    pub fn resealing(&self) -> Arc<Reseal> {
        self.reseal.clone()
    }

    /// The key a deploy holding the stage's live Stack lease keys its
    /// secrets digests with (an HMAC rather than a bare hash, so a digest
    /// stored in State reveals nothing about a low-entropy secret), derived
    /// from the secrets identity for that stack and stage alone, so it is
    /// never stored and differs between stacks. Hex.
    pub async fn digest_key(
        &self,
        stack: &str,
        stage: &str,
        presented: &Presented,
    ) -> Result<String, Error> {
        let Some(sealer) = &self.sealer else {
            return Err(Error::Conflict(secrets::commit_sets::identity_required()));
        };
        self.fenced(stack, stage, presented, "the digest key was read", async {
            Ok(())
        })
        .await?;
        let purpose = format!("organism secrets digest v1\0{stack}\0{stage}");
        Ok(token::hex(&sealer.derive(purpose.as_bytes())))
    }

    /// `value` as it is stored at `path`: every Redacted value sealed.
    /// Refuses a value over a limit or holding the envelope key, and, without
    /// a secrets identity, one holding a Redacted value, which would otherwise
    /// be stored in plaintext.
    fn sealed(&self, path: &Path, value: &Value) -> Result<Value, Error> {
        let key = state_key(path);
        // Every sealed subtree carries the key beside its path.
        if key.len() > seal::MAX_PATH {
            return Err(Error::Invalid(format!(
                "a resource's State key may take at most {} bytes",
                seal::MAX_PATH
            )));
        }
        if let Some(over) = seal::over_limit(value) {
            return Err(Error::Invalid(over));
        }
        if seal::reserved(value) {
            return Err(Error::Invalid(format!(
                "a State value may not hold the key {}, which only organismd writes",
                seal::SEALED
            )));
        }
        let mut sealed = value.clone();
        match &self.sealer {
            Some(sealer) => {
                seal::seal(scope(path, &key), &mut sealed, sealer, &mut Vec::new())
                    .map_err(Error::Internal)?;
            }
            None if seal::unsealed(&sealed) => {
                return Err(Error::Conflict(format!(
                    "the State value holds a Redacted value, which organismd stores only sealed, and {}",
                    secrets::commit_sets::identity_required()
                )));
            }
            None => {}
        }
        Ok(sealed)
    }

    /// Seals what can be sealed of a value about to be stored for `scope`.
    fn seal_stored(&self, scope: seal::Scope, value: &mut Value) -> anyhow::Result<()> {
        if let Some(sealer) = &self.sealer {
            seal::seal(scope, value, sealer, &mut Vec::new())?;
        }
        Ok(())
    }

    pub async fn stacks(&self) -> Result<Vec<String>, Error> {
        let live: Vec<_> = futures::stream::iter(self.named(None).await?)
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
        let live: Vec<_> = futures::stream::iter(self.named(Some(stack)).await?)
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
        Ok(self
            .resources_view(stack, stage)
            .await?
            .into_iter()
            .map(|(fqn, _)| fqn)
            .collect())
    }

    /// Resolve one accepted root for the entire operation. Only stages with
    /// untouched raw State need to consult the old shadow/baseline paths.
    async fn resources_view(
        &self,
        stack: &str,
        stage: &str,
    ) -> Result<Vec<(String, Value)>, Error> {
        let prefix = resources(stack, stage)?;
        let (root, snapshot) = self.accepted(stack, stage).await?;
        let mut names: Vec<String> = snapshot
            .values
            .keys()
            .filter_map(|key| key.strip_prefix("resources/")?.strip_suffix(".json"))
            .map(str::to_string)
            .collect();
        if !snapshot.cleared && (root.is_none() || snapshot.legacy_resources) {
            for source in [&prefix, &baseline(&prefix)] {
                let listed: Vec<_> = self
                    .bucket
                    .store()
                    .list(Some(source))
                    .map_ok(|meta| meta.location)
                    .try_collect()
                    .await
                    .context("list the stage's resources")
                    .map_err(Error::Internal)?;
                names.extend(
                    listed.into_iter().filter_map(|path| {
                        path.filename()?.strip_suffix(".json").map(str::to_string)
                    }),
                );
            }
        }
        names.sort();
        names.dedup();
        let live: Vec<_> = futures::stream::iter(names)
            .map(|name| {
                let snapshot = &snapshot;
                async move {
                    let fqn = decode(&name)?;
                    let path = resource(stack, stage, &fqn)?;
                    let value = self.resolve(snapshot, &path).await?;
                    Ok::<_, Error>(value.map(|value| (fqn, value)))
                }
            })
            .buffered(READ_CONCURRENCY)
            .try_collect()
            .await?;
        Ok(live.into_iter().flatten().collect())
    }

    /// The resource's state, or `None` when there is none.
    pub async fn get(&self, stack: &str, stage: &str, fqn: &str) -> Result<Option<Value>, Error> {
        self.read(stack, stage, &resource(stack, stage, fqn)?).await
    }

    /// Every resource of the stage still in replacement cleanup.
    pub async fn replaced(&self, stack: &str, stage: &str) -> Result<Vec<Value>, Error> {
        Ok(self
            .resources_view(stack, stage)
            .await?
            .into_iter()
            .map(|(_, value)| value)
            .filter(|state| state.get("status").and_then(Value::as_str) == Some("replaced"))
            .collect())
    }

    /// Seals `value` and commits it at `path`. The Stack lease is checked
    /// before the value is, so a caller without one costs no sealing, and
    /// again, as for every write, up to the commit.
    async fn put(
        &self,
        stack: &str,
        stage: &str,
        path: &Path,
        presented: &Presented,
        value: &Value,
    ) -> Result<(), Error> {
        let sealed = async { self.sealed(path, value) };
        let value = self
            .fenced(stack, stage, presented, "the value was sealed", sealed)
            .await?;
        self.write(
            stack,
            stage,
            presented,
            self.commit_state(stack, stage, path, presented.lease(), Some(&value)),
        )
        .await
    }

    pub async fn set(
        &self,
        stack: &str,
        stage: &str,
        fqn: &str,
        presented: &Presented,
        value: &Value,
    ) -> Result<(), Error> {
        let path = resource(stack, stage, fqn)?;
        self.put(stack, stage, &path, presented, value).await
    }

    pub async fn delete(
        &self,
        stack: &str,
        stage: &str,
        fqn: &str,
        presented: &Presented,
    ) -> Result<(), Error> {
        let path = resource(stack, stage, fqn)?;
        self.write(
            stack,
            stage,
            presented,
            self.commit_state(stack, stage, &path, presented.lease(), None),
        )
        .await
    }

    /// The stack's output at the stage, or `None` when it has none.
    pub async fn output(&self, stack: &str, stage: &str) -> Result<Option<Value>, Error> {
        self.read(stack, stage, &output(stack, stage)?).await
    }

    pub async fn set_output(
        &self,
        stack: &str,
        stage: &str,
        presented: &Presented,
        value: &Value,
    ) -> Result<(), Error> {
        let path = output(stack, stage)?;
        self.put(stack, stage, &path, presented, value).await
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
        presented: &Presented,
    ) -> Result<(), Error> {
        if let Some(stage) = stage {
            stage_path(stack, stage)?;
            return self
                .write(
                    stack,
                    stage,
                    presented,
                    self.publish(
                        stack,
                        stage,
                        STAGE_TOMBSTONE.to_string(),
                        presented.lease(),
                        None,
                    ),
                )
                .await;
        }
        valid("stack", stack)?;
        let Some(token) = presented.lease() else {
            return Err(Error::Conflict(format!(
                "deleting stack {stack} needs the Stack lease of one of its stages; no Stack lease token was presented"
            )));
        };
        let token_digest = digest(token);
        let gate = self.gate(stack);
        let _exclusive = gate.write().await;
        let mut mine = None;
        for (_, stage) in self.leased_stages(Some(stack)).await? {
            let lease = self.stage_lease(stack, &stage);
            let Known::Held(record, _) = self.known(&lease, stack, &stage).await? else {
                continue;
            };
            let Some(remaining) = record.remaining() else {
                continue;
            };
            if !record.names(&token_digest) {
                return Err(held_by(stack, &stage, &record, remaining));
            }
            mine = Some((stage, lease));
        }
        let Some((mine_stage, mine)) = mine else {
            return Err(Error::Conflict(format!(
                "deleting stack {stack} needs the Stack lease of one of its stages, and the presented token names none that is live"
            )));
        };
        tokio::select! {
            biased;
            () = lost(mine.known.subscribe(), &token_digest) => {
                // Expiry must invalidate an in-flight CAS before returning 409,
                // just as it does for a single-stage write.
                self.fence_expired(&mine, stack, &mine_stage, &token_digest).await?;
                Err(Error::Conflict(format!(
                    "the Stack lease presented for deleting stack {stack} ran out before the delete finished; renew it more often"
                )))
            }
            id = presented.validity.clone().ended() => {
                self.fence_abandoned(stack, &mine_stage, &token_digest).await?;
                Err(cut_off(&id, "the delete finished"))
            }
            deleted = async {
                for stage in self.named(Some(stack)).await? {
                    // A release may already have committed while its storage
                    // response is held, leaving the in-memory watcher live.
                    // Check the durable lease before touching another stage.
                    self.delete_authority(stack, &mine_stage, &token_digest).await?;
                    // A legacy stage may have State but no Stack lease yet.
                    // Install an inactive, retained root before tombstoning it.
                    self.ensure_stage_root(stack, &stage).await?;
                    if let Err(error) = self.publish(
                        stack, &stage, STAGE_TOMBSTONE.to_string(),
                        (stage == mine_stage).then_some(token), None,
                    ).await {
                        // A presenting-stage publish can fail after a release
                        // committed but before its response updated the watcher.
                        self.delete_authority(stack, &mine_stage, &token_digest).await?;
                        return Err(Error::Internal(error));
                    }
                }
                // Even an empty stack must not answer 204 after authority
                // ended during its scan or last tombstone.
                self.delete_authority(stack, &mine_stage, &token_digest).await
            } => deleted,
        }
    }

    /// Read through a possibly stale in-memory lease view. Renew/release
    /// remain independent of the stack gate and of blocked State requests.
    async fn delete_authority(&self, stack: &str, stage: &str, token: &str) -> Result<(), Error> {
        let known = self.read_lease(&lease_path(stack, stage)?).await?;
        if let Known::Held(record, _) = known
            && record.names(token)
        {
            if record.remaining().is_some() {
                return Ok(());
            }
            // A timed-out lease needs a durable CAS before a 409, even if
            // its in-memory watch has not observed the expiry yet.
            self.fence_expired(&self.stage_lease(stack, stage), stack, stage, token)
                .await?;
        }
        Err(Error::Conflict(format!(
            "the Stack lease presented for deleting stack {stack} ran out before the delete finished; renew it more often"
        )))
    }

    /// Give a legacy stage an inactive root without ever creating an absent
    /// window on a stage which already has one. Called under the stack gate.
    async fn ensure_stage_root(&self, stack: &str, stage: &str) -> Result<(), Error> {
        let lease = self.stage_lease(stack, stage);
        let _transition = lease.transition.lock().await;
        let path = lease_path(stack, stage)?;
        loop {
            if !matches!(self.load(&lease, &path).await?, Known::Absent) {
                return Ok(());
            }
            let record = LeaseRecord {
                nonce: new_token().map_err(Error::Internal)?,
                ..LeaseRecord::default()
            };
            match self
                .write_lease(&lease, stack, stage, &path, record, PutMode::Create)
                .await
            {
                Ok(()) => return Ok(()),
                Err(Error::Conflict(_)) => continue,
                Err(error) => return Err(error),
            }
        }
    }

    /// Takes the Stack lease, or refuses at once while another deploy holds
    /// it. A whole-stack delete in progress holds it off until it is done.
    pub async fn acquire(
        &self,
        stack: &str,
        stage: &str,
        ttl: Duration,
        holder: String,
        validity: &Validity,
    ) -> Result<Grant, Error> {
        let path = lease_path(stack, stage)?;
        let ttl_seconds = ttl.as_secs();
        if !(1..=MAX_TTL.as_secs()).contains(&ttl_seconds) {
            return Err(Error::Invalid(format!(
                "ttlSeconds: must be between 1 and {}",
                MAX_TTL.as_secs()
            )));
        }
        // The refusal another deploy gets names the holder, and its CLI
        // prints that to a terminal or a CI log.
        if holder.len() > MAX_HOLDER {
            return Err(Error::Invalid(format!(
                "holder: must be at most {MAX_HOLDER} bytes"
            )));
        }
        if holder.chars().any(char::is_control) {
            return Err(Error::Invalid(
                "holder: must not hold control characters".to_string(),
            ));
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
        // Under the transition, so a revocation that ends the token's leases
        // (`end_leases`) either comes first or finds this one.
        validity.check()?;
        if let Some((record, remaining)) = live(&known) {
            return Err(held_by(stack, stage, &record, remaining));
        }
        let (mode, state_root) = match known {
            Known::Held(old, version) => (PutMode::Update(version), old.state_root),
            _ => (PutMode::Create, None),
        };
        let token = new_token().map_err(Error::Internal)?;
        let record = LeaseRecord {
            token: digest(&token),
            holder,
            ttl_seconds,
            expires_at: lease_expiry(ttl_seconds, validity.token().as_ref()),
            api_token: validity.token(),
            state_root,
            nonce: new_token().map_err(Error::Internal)?,
        };
        self.write_lease(&lease, stack, stage, &path, record.clone(), mode)
            .await?;
        Ok(grant(token, record))
    }

    /// Pushes the lease's expiry a full TTL out, or to the end of the API
    /// token that took it. Refused once it has expired. It never waits on
    /// state writes, which follow the new expiry.
    pub async fn renew(
        &self,
        stack: &str,
        stage: &str,
        presented: &Presented,
    ) -> Result<Grant, Error> {
        let renewed = self
            .transition(stack, stage, |known| {
                presented.validity.check()?;
                let (record, ..) = held(stack, stage, known, presented.lease())?;
                let api_token = record
                    .api_token
                    .clone()
                    .or_else(|| presented.validity.token());
                Ok(Some(LeaseRecord {
                    expires_at: lease_expiry(record.ttl_seconds, api_token.as_ref()),
                    api_token,
                    ..record
                }))
            })
            .await?
            .expect("a held lease is renewed");
        let token = presented.lease().expect("a held lease was presented");
        Ok(grant(token.to_string(), renewed))
    }

    /// Hands the lease back, so the next deploy can take it at once. State
    /// writes still in flight under it are abandoned.
    pub async fn release(
        &self,
        stack: &str,
        stage: &str,
        presented: &Presented,
    ) -> Result<(), Error> {
        self.transition(stack, stage, |known| {
            // Retain the accepted root when handing the lease back.
            let (record, ..) = held(stack, stage, known, presented.lease())?;
            Ok(Some(LeaseRecord {
                expires_at: 0,
                ..record
            }))
        })
        .await
        .map(drop)
    }

    /// Ends every live Stack lease whose API token is not among those `stored`
    /// knows, which a daemon that died while revoking the token left.
    /// organismd's own view of the leases isn't touched otherwise.
    pub async fn end_orphaned_leases(&self, stored: impl Fn(&str) -> bool) -> Result<(), Error> {
        let taken: Vec<Option<TokenRef>> = futures::stream::iter(self.leased_stages(None).await?)
            .map(|(stack, stage)| async move {
                Ok::<_, Error>(match self.read_lease(&lease_path(&stack, &stage)?).await? {
                    Known::Held(record, _) if record.remaining().is_some() => record.api_token,
                    _ => None,
                })
            })
            .buffer_unordered(READ_CONCURRENCY)
            .try_collect()
            .await?;
        let orphaned: BTreeSet<String> = (taken.into_iter().flatten())
            .map(|token| token.id)
            .filter(|id| !stored(id))
            .collect();
        for id in orphaned {
            self.end_leases(&id).await?;
        }
        Ok(())
    }

    /// The stack and stage of every Stack lease in the bucket, live or not,
    /// or of those of `stack` alone.
    async fn leased_stages(
        &self,
        stack: Option<&str>,
    ) -> Result<BTreeSet<(String, String)>, Error> {
        let mut prefix = Path::from(LEASES);
        if let Some(stack) = stack {
            prefix = prefix.join(stack);
        }
        let stored: Vec<Path> = self
            .bucket
            .store()
            .list(Some(&prefix))
            .map_ok(|meta| meta.location)
            .try_collect()
            .await
            .context("list the Stack leases")
            .map_err(Error::Internal)?;
        stored
            .iter()
            .filter_map(|path| {
                let mut segments = path.as_ref().split('/').skip(2);
                let stack = segments.next()?;
                Some((stack, segments.next()?.strip_suffix(".json")?))
            })
            .map(|(stack, stage)| Ok((decode(stack)?, decode(stage)?)))
            .collect()
    }

    /// Ends every live Stack lease the stored API token `id` took, as a
    /// release does, and answers how many. Called once the token is revoked:
    /// a lease it was still taking then is either refused or ended here,
    /// since both hold the lease's transition.
    pub async fn end_leases(&self, id: &str) -> Result<usize, Error> {
        let mut stages = self.leased_stages(None).await?;
        // One being taken for the first time isn't in the bucket yet.
        stages.extend(
            self.leases
                .lock()
                .expect("the lease map is never poisoned")
                .entries
                .keys()
                .cloned(),
        );
        let ended: Vec<_> = futures::stream::iter(stages)
            .map(|(stack, stage)| async move {
                let path = lease_path(&stack, &stage)?;
                let lease = self.stage_lease(&stack, &stage);
                let _transition = lease.transition.lock().await;
                // A write whose outcome organismd never learned may have
                // given the token a lease its own view lacks.
                self.reload(&lease, &path).await?;
                self.transition_held(&lease, &stack, &stage, |known| {
                    let Known::Held(record, _) = known else {
                        return Ok(None);
                    };
                    let took = record.api_token.as_ref().is_some_and(|by| by.id == id);
                    Ok((took && record.remaining().is_some()).then(|| LeaseRecord {
                        expires_at: 0,
                        ..record.clone()
                    }))
                })
                .await
            })
            .buffer_unordered(READ_CONCURRENCY)
            .collect()
            .await;
        // Only now, so one that failed left none of the others live.
        let ended: Vec<_> = ended.into_iter().collect::<Result<_, _>>()?;
        Ok(ended.into_iter().flatten().count())
    }

    /// Gives a live lease a fresh nonce, so a State-root CAS an abandoned
    /// request already sent under it can't land any more, and leaves it to
    /// its holder.
    async fn fence_abandoned(&self, stack: &str, stage: &str, token: &str) -> Result<(), Error> {
        self.transition(stack, stage, |known| {
            Ok(match known {
                Known::Held(record, _) if record.names(token) && record.remaining().is_some() => {
                    Some(record.clone())
                }
                _ => None,
            })
        })
        .await
        .map(drop)
    }

    /// Writes the lease record `next` makes of organismd's view of the
    /// lease, under a fresh nonce, asking it again whenever a concurrent
    /// State commit changed the root first. `None` leaves the lease alone.
    async fn transition(
        &self,
        stack: &str,
        stage: &str,
        next: impl Fn(&Known) -> Result<Option<LeaseRecord>, Error>,
    ) -> Result<Option<LeaseRecord>, Error> {
        lease_path(stack, stage)?;
        let lease = self.stage_lease(stack, stage);
        let _transition = lease.transition.lock().await;
        self.transition_held(&lease, stack, stage, next).await
    }

    /// [`Stacks::transition`], for a caller already holding the transition.
    async fn transition_held(
        &self,
        lease: &StageLease,
        stack: &str,
        stage: &str,
        next: impl Fn(&Known) -> Result<Option<LeaseRecord>, Error>,
    ) -> Result<Option<LeaseRecord>, Error> {
        let path = lease_path(stack, stage)?;
        loop {
            let known = self.load(lease, &path).await?;
            let (Some(record), Known::Held(_, version)) = (next(&known)?, known) else {
                return Ok(None);
            };
            let record = LeaseRecord {
                nonce: new_token().map_err(Error::Internal)?,
                ..record
            };
            let mode = PutMode::Update(version);
            match self
                .write_lease(lease, stack, stage, &path, record.clone(), mode)
                .await
            {
                Ok(()) => return Ok(Some(record)),
                Err(Error::Conflict(_)) => continue,
                Err(error) => return Err(error),
            }
        }
    }

    /// Runs `work` only if `presented` names the stage's live Stack lease, as
    /// organismd's own view of it has it, and abandons it the moment that
    /// lease stops being live: it expires, is released, or changes hands.
    /// Renewals push that moment out. The end of the request's own API token
    /// abandons it too, whichever token took the lease. `what` names the work
    /// in the refusal.
    pub async fn fenced<T>(
        &self,
        stack: &str,
        stage: &str,
        presented: &Presented,
        what: &str,
        work: impl Future<Output = Result<T, Error>>,
    ) -> Result<T, Error> {
        lease_path(stack, stage)?;
        let lease = self.stage_lease(stack, stage);
        let known = self.known(&lease, stack, stage).await?;
        held(stack, stage, &known, presented.lease())?;
        if let Some(id) = presented.validity.ended_by() {
            return Err(cut_off(id, what));
        }
        let token = digest(presented.lease().expect("a held lease was presented"));
        tokio::select! {
            biased;
            () = lost(lease.known.subscribe(), &token) => {
                // Expiry, unlike explicit release/acquisition, needs a
                // durable CAS fence before answering 409: an already-sent
                // State-root CAS could otherwise land in the absence window.
                self.fence_expired(&lease, stack, stage, &token).await?;
                Err(Error::Conflict(format!(
                    "the Stack lease of stack {stack} stage {stage} ran out before {what}; renew it more often"
                )))
            },
            id = presented.validity.clone().ended() => {
                self.fence_abandoned(stack, stage, &token).await?;
                Err(cut_off(&id, what))
            },
            done = work => done,
        }
    }

    async fn fence_expired(
        &self,
        lease: &StageLease,
        stack: &str,
        stage: &str,
        token: &str,
    ) -> Result<(), Error> {
        let _transition = lease.transition.lock().await;
        let path = lease_path(stack, stage)?;
        let known = lease.known.borrow().clone();
        let Known::Held(accepted, _) = &known else {
            return match known {
                Known::Unloaded => Err(Error::Internal(anyhow::anyhow!(
                    "cannot confirm the expired Stack lease's State fence"
                ))),
                Known::Absent => Ok(()),
                Known::Held(_, _) => unreachable!(),
            };
        };
        if !accepted.names(token) || accepted.remaining().is_some() {
            return Ok(());
        }
        // Preserve only the last generation this daemon acknowledged. A
        // competing, abandoned commit may have landed without returning to
        // its caller; it must not become the accepted root on expiration.
        let root = accepted.state_root.clone();
        loop {
            let fresh = self.read_lease(&path).await?;
            let Known::Held(record, version) = fresh else {
                return Ok(());
            };
            if !record.names(token) || record.remaining().is_some() {
                return Ok(());
            }
            let fenced = LeaseRecord {
                expires_at: 0,
                state_root: root.clone(),
                nonce: new_token().map_err(Error::Internal)?,
                ..record
            };
            match self
                .write_lease(lease, stack, stage, &path, fenced, PutMode::Update(version))
                .await
            {
                Ok(()) => return Ok(()),
                Err(Error::Conflict(_)) => continue,
                Err(error) => return Err(error),
            }
        }
    }

    /// Runs a state write for the stage under its Stack lease, as
    /// [`Stacks::fenced`] does.
    async fn write<T>(
        &self,
        stack: &str,
        stage: &str,
        presented: &Presented,
        write: impl Future<Output = anyhow::Result<T>>,
    ) -> Result<T, Error> {
        lease_path(stack, stage)?;
        let gate = self.gate(stack);
        let _shared = gate.read().await;
        let write = async {
            write.await.map_err(|error| match bucket::lost_race(&error) {
                true => Error::Conflict(format!(
                    "the state of stack {stack} stage {stage} changed while it was being written; try again"
                )),
                false => Error::Internal(error),
            })
        };
        self.fenced(stack, stage, presented, "the write landed", write)
            .await
    }

    fn stage_lease(&self, stack: &str, stage: &str) -> Arc<StageLease> {
        let mut leases = self.leases.lock().expect("the lease map is never poisoned");
        leases.get(
            (stack.to_string(), stage.to_string()),
            || StageLease {
                transition: tokio::sync::Mutex::new(()),
                commit: tokio::sync::Mutex::new(()),
                known: watch::Sender::new(Known::Unloaded),
            },
            |lease| match &*lease.known.borrow() {
                Known::Held(record, _) => record.remaining().is_some(),
                Known::Unloaded | Known::Absent => false,
            },
        )
    }

    fn gate(&self, stack: &str) -> Arc<RwLock<()>> {
        let mut gates = self.gates.lock().expect("the gate map is never poisoned");
        gates.get(stack.to_string(), RwLock::default, |_| false)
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

    /// Reads the lease from the bucket whatever organismd's view of it, for a
    /// caller already holding the transition.
    async fn reload(&self, lease: &StageLease, path: &Path) -> Result<(), Error> {
        let known = lease.known.borrow().clone();
        let fresh = self.read_lease(path).await?;
        match known {
            // A State commit may have moved the view on since the read.
            Known::Held(_, version) => replace_if_version(lease, &version, fresh),
            Known::Unloaded | Known::Absent => {
                lease.known.send_replace(fresh);
            }
        }
        Ok(())
    }

    /// The lease at `path` with its version. An unreadable lease can't name a
    /// live holder, so it reads as expired.
    async fn read_lease(&self, path: &Path) -> Result<Known, Error> {
        let stored = (self.bucket.get_versioned(path).await)
            .context("read the Stack lease")
            .map_err(Error::Internal)?;
        let Some((body, version)) = stored else {
            return Ok(Known::Absent);
        };
        let record = serde_json::from_slice(&body).unwrap_or_default();
        Ok(Known::Held(record, version))
    }

    /// Writes the lease record and makes it organismd's view of the lease. A
    /// write that failed but is found to have landed is a success.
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
        let expected = match &mode {
            PutMode::Update(version) => Some(version.clone()),
            _ => None,
        };
        let written = self.bucket.put_conditional(path, body, mode).await;
        let replace = |next: Known| match &expected {
            Some(expected) => replace_if_version(lease, expected, next),
            None => {
                lease.known.send_replace(next);
            }
        };
        match written {
            Ok(written) => {
                replace(Known::Held(record, written));
                Ok(())
            }
            Err(error) => {
                // A State commit may have won the CAS concurrently. Never
                // signal lease loss for an unconfirmed storage error: that
                // would let a request answer 409 without a durable fence.
                if let Ok(fresh) = self.read_lease(path).await {
                    let landed =
                        matches!(&fresh, Known::Held(stored, _) if stored.nonce == record.nonce);
                    replace(fresh);
                    if landed {
                        return Ok(());
                    }
                }
                Err(match bucket::lost_race(&error) {
                    true => Error::Conflict(format!(
                        "another deploy took the Stack lease of stack {stack} stage {stage} first"
                    )),
                    false => Error::Internal(error.context("write the Stack lease")),
                })
            }
        }
    }

    /// Prepare an immutable baseline before any request can change a legacy
    /// State object. Readers use it instead of an uncommitted/late shadow PUT.
    async fn prepare(&self, path: &Path) -> anyhow::Result<()> {
        let marker = baseline(path);
        if self.bucket.store().head(&marker).await.is_ok() {
            return Ok(());
        }
        let mut value = self.read_raw(path).await.map_err(|error| match error {
            Error::Internal(error) => error,
            _ => anyhow::anyhow!("read the State baseline"),
        })?;
        if let Some(value) = &mut value {
            self.seal_stored(scope(path, &state_key(path)), value)?;
        }
        let body = serde_json::to_vec(&StateValue::new(value))?;
        let created = (self.bucket)
            .put_conditional(&marker, body, PutMode::Create)
            .await;
        match created {
            Err(error) if bucket::lost_race(&error) => Ok(()),
            other => other.map(drop),
        }
    }

    /// Write an immutable snapshot, then atomically publish its id by CAS
    /// of the Stack lease record. Renew/release never wait on a blocked
    /// snapshot PUT or commit CAS; they race it and the loser retries or stops.
    async fn commit_state(
        &self,
        stack: &str,
        stage: &str,
        path: &Path,
        token: Option<&str>,
        value: Option<&Value>,
    ) -> anyhow::Result<()> {
        self.prepare(path).await?;
        // The legacy key remains as a shadow for bucket-visible inspection;
        // State reads never trust it once its baseline exists.
        self.put_state(path, value).await?;
        self.publish(stack, stage, state_key(path), token, value)
            .await
    }

    /// Commit a resource or stage tombstone by changing the same accepted
    /// root as ordinary writes. Physical removal is not a logical commit.
    /// Commits of one stage take turns. One that outlasts its turn goes on
    /// beside the next, and the CAS decides between them.
    async fn publish(
        &self,
        stack: &str,
        stage: &str,
        key: String,
        token: Option<&str>,
        value: Option<&Value>,
    ) -> anyhow::Result<()> {
        let lease = self.stage_lease(stack, stage);
        let turn = lease.commit.lock().await;
        let mut commit = std::pin::pin!(self.advance(&lease, stack, stage, key, token, value));
        match tokio::time::timeout(COMMIT_TURN, &mut commit).await {
            Ok(done) => done,
            Err(_) => {
                drop(turn);
                commit.await
            }
        }
    }

    /// Advances the accepted root to a snapshot with the change, starting
    /// again from the new record whenever another write of it came first.
    async fn advance(
        &self,
        lease: &StageLease,
        stack: &str,
        stage: &str,
        key: String,
        token: Option<&str>,
        value: Option<&Value>,
    ) -> anyhow::Result<()> {
        let token = token.map(digest);
        let lease_key = lease_path(stack, stage).map_err(|_| anyhow::anyhow!("invalid stage"))?;
        loop {
            let known = self
                .read_lease(&lease_key)
                .await
                .map_err(|_| anyhow::anyhow!("read the Stack lease for State commit"))?;
            let Known::Held(record, version) = known else {
                anyhow::bail!("the Stack lease was released before the State commit");
            };
            if let Some(token) = &token
                && (!record.names(token) || record.remaining().is_none())
            {
                anyhow::bail!("the Stack lease expired before the State commit");
            }
            // A tombstone keeps nothing of the accepted snapshot, so it
            // doesn't read it: a stage whose snapshot no longer parses can
            // still be deleted.
            let mut snapshot = match key == STAGE_TOMBSTONE {
                true => StateSnapshot {
                    values: BTreeMap::new(),
                    cleared: true,
                    legacy_resources: false,
                },
                false => {
                    self.snapshot(stack, stage, record.state_root.as_deref())
                        .await?
                }
            };
            if key != STAGE_TOMBSTONE {
                if record.state_root.is_none() {
                    // After the first commit, freshly created stages need no
                    // raw-key listing. A preexisting raw resource not touched
                    // by this write still needs the legacy fallback.
                    let prefix =
                        resources(stack, stage).map_err(|_| anyhow::anyhow!("invalid stage"))?;
                    let listed: Vec<_> = self
                        .bucket
                        .store()
                        .list(Some(&prefix))
                        .map_ok(|meta| meta.location)
                        .try_collect()
                        .await?;
                    for path in listed {
                        if state_key(&path) == key {
                            continue;
                        }
                        // A competing, uncommitted first write may have
                        // prepared its shadow already. Its immutable baseline
                        // distinguishes a real raw value from a new key whose
                        // original value was absent.
                        if let Some(bytes) = self.bucket.get_path(&baseline(&path)).await? {
                            let original: StateValue = serde_json::from_slice(&bytes)
                                .context("parse the State baseline")?;
                            if !original.deleted {
                                snapshot.legacy_resources = true;
                                break;
                            }
                        } else if self.bucket.get_path(&path).await?.is_some() {
                            // Raw JSON predates this mutation; even a shadow
                            // marker without a baseline is ambiguous, so
                            // conservatively keep the fallback.
                            snapshot.legacy_resources = true;
                            break;
                        }
                    }
                }
                // Retain explicit deletions: a missing entry could still
                // refer to an untouched raw State key before the first clear.
                snapshot
                    .values
                    .insert(key.clone(), StateValue::new(value.cloned()));
            }
            // Seals what an older, unsealed snapshot carried over.
            let stage_root = journal_path(stack, stage, "");
            for (key, entry) in &mut snapshot.values {
                self.seal_stored(scope(&stage_root, key), &mut entry.value)?;
            }
            let id = new_token()?;
            let bytes = serde_json::to_vec(&snapshot)?;
            self.bucket
                .put_conditional(&journal_path(stack, stage, &id), bytes, PutMode::Create)
                .await?;
            let next = LeaseRecord {
                state_root: Some(id),
                nonce: new_token()?,
                ..record
            };
            let bytes = serde_json::to_vec(&next)?;
            let result = (self.bucket)
                .put_conditional(&lease_key, bytes, PutMode::Update(version.clone()))
                .await;
            match result {
                Ok(written) => {
                    replace_if_version(lease, &version, Known::Held(next, written));
                    if key != STAGE_TOMBSTONE {
                        self.rotated(stack, stage, &snapshot).await;
                    }
                    return Ok(());
                }
                Err(error) if bucket::lost_race(&error) => {
                    // A renewal, release or another State commit won the CAS.
                    // Keep lease watchers live across an ordinary renewal or
                    // competing commit rather than falsely reporting loss.
                    let fresh = self.read_lease(&lease_key).await.map_err(|_| {
                        anyhow::anyhow!("reload the Stack lease after a State conflict")
                    })?;
                    replace_if_version(lease, &version, fresh);
                }
                Err(error) => return Err(error),
            }
        }
    }

    /// Write a shadow generation for backwards compatibility; the lease
    /// record's accepted root, not this key, determines visibility.
    async fn put_state(&self, path: &Path, value: Option<&Value>) -> anyhow::Result<()> {
        let generation = StateGeneration {
            nonce: new_token()?,
            deleted: value.is_none(),
            value: value.cloned().unwrap_or(Value::Null),
        };
        let mut body = GENERATION_MAGIC.to_vec();
        body.extend(serde_json::to_vec(&generation).context("encode the state generation")?);
        let mode = self.bucket.mode_for(path).await?;
        self.bucket.put_conditional(path, body, mode).await?;
        Ok(())
    }

    /// Read the accepted snapshot in one bucket GET, independent of the
    /// number of writes. The lease root is the only publication point.
    async fn snapshot(
        &self,
        stack: &str,
        stage: &str,
        root: Option<&str>,
    ) -> anyhow::Result<StateSnapshot> {
        let Some(id) = root else {
            return Ok(StateSnapshot::default());
        };
        let bytes = self
            .bucket
            .get_path(&journal_path(stack, stage, id))
            .await?
            .ok_or_else(|| anyhow::anyhow!("missing committed State snapshot {id}"))?;
        serde_json::from_slice(&bytes).context("parse the committed State snapshot")
    }

    /// An abandoned shadow cannot change the accepted snapshot. Untouched
    /// keys in stages containing raw State still use their prepared baseline.
    async fn read(&self, stack: &str, stage: &str, path: &Path) -> Result<Option<Value>, Error> {
        let (_, snapshot) = self.accepted(stack, stage).await?;
        self.resolve(&snapshot, path).await
    }

    /// The stage's accepted root, as organismd's view of its lease has it,
    /// and the snapshot it names.
    async fn accepted(
        &self,
        stack: &str,
        stage: &str,
    ) -> Result<(Option<String>, StateSnapshot), Error> {
        let lease = self.stage_lease(stack, stage);
        let root = match self.known(&lease, stack, stage).await? {
            Known::Held(record, _) => record.state_root,
            _ => None,
        };
        let snapshot = self
            .snapshot(stack, stage, root.as_deref())
            .await
            .map_err(Error::Internal)?;
        Ok((root, snapshot))
    }

    /// The value at `path` in `snapshot`, falling back to its baseline or
    /// raw State only for a key the snapshot never touched before a clear.
    /// Sealed values come back opened.
    async fn resolve(&self, snapshot: &StateSnapshot, path: &Path) -> Result<Option<Value>, Error> {
        let key = state_key(path);
        let value = match snapshot.values.get(&key) {
            Some(value) => value.clone().into_value(),
            None if snapshot.cleared => None,
            None => self.read_fallback(path).await?,
        };
        let Some(mut value) = value else {
            return Ok(None);
        };
        seal::open(scope(path, &key), &mut value, self.sealer.as_ref()).map_err(Error::Internal)?;
        Ok(Some(value))
    }

    async fn read_fallback(&self, path: &Path) -> Result<Option<Value>, Error> {
        if let Some(bytes) = self
            .bucket
            .get_path(&baseline(path))
            .await
            .map_err(Error::Internal)?
        {
            let baseline: StateValue = serde_json::from_slice(&bytes)
                .context("parse the State baseline")
                .map_err(Error::Internal)?;
            return Ok(baseline.into_value());
        }
        self.read_raw(path).await
    }

    async fn read_raw(&self, path: &Path) -> Result<Option<Value>, Error> {
        let Some(body) = self.bucket.get_path(path).await.map_err(Error::Internal)? else {
            return Ok(None);
        };
        let Some(encoded) = body.strip_prefix(GENERATION_MAGIC) else {
            let value = serde_json::from_slice(&body)
                .with_context(|| format!("parse legacy State at {path}"))
                .map_err(Error::Internal)?;
            return Ok(Some(value));
        };
        let generation: StateGeneration = serde_json::from_slice(encoded)
            .with_context(|| format!("parse the state generation at {path}"))
            .map_err(Error::Internal)?;
        Ok((!generation.deleted).then_some(generation.value))
    }

    /// The names of the stacks, or of `stack`'s stages, with State or
    /// baselines stored.
    async fn named(&self, stack: Option<&str>) -> Result<Vec<String>, Error> {
        let mut names = Vec::new();
        for root in [STATE, BASELINES] {
            let prefix = match stack {
                Some(stack) => Path::from(root).join(stack),
                None => Path::from(root),
            };
            names.extend(self.children(&prefix).await?);
        }
        names.sort();
        names.dedup();
        Ok(names)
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
    managed_by: ManagedBy,
    presented: Presented,
    /// The Scope of the deploy token that presented the lease, whose Apps
    /// are the only ones it reaches (ADR 0016); `None` for an admin.
    scope: Option<Arc<Scope>>,
}

impl Claim {
    pub fn new(
        stacks: Arc<Stacks>,
        managed_by: ManagedBy,
        presented: Presented,
    ) -> Result<Self, Error> {
        lease_path(&managed_by.stack, &managed_by.stage)?;
        Ok(Self {
            stacks,
            managed_by,
            presented,
            scope: None,
        })
    }

    /// The claim as a deploy token of `scope` presents it, refused unless
    /// the lease is one of the Scope's stages.
    pub fn scoped(self, scope: Arc<Scope>) -> Result<Self, Error> {
        let ManagedBy { stack, stage } = &self.managed_by;
        access::reach_stage(Some(&scope), stack, stage)?;
        Ok(Self {
            scope: Some(scope),
            ..self
        })
    }

    /// Refuses a takeover of App `app`, now managed by `managed_by`, unless
    /// the lease is live and, for a deploy token, the App is already in its
    /// Scope: a deploy token may move an App between its own stages, never
    /// take one from another stack.
    async fn check_takeover(&self, app: &str, managed_by: Option<&ManagedBy>) -> Result<(), Error> {
        access::reach_app(self.scope.as_deref(), app, managed_by)?;
        self.check().await
    }

    /// Refuses unless the lease is live.
    async fn check(&self) -> Result<(), Error> {
        self.fence("the change was checked", async { Ok(()) }).await
    }

    /// Runs `work` only while the lease is live, abandoning it, and dropping
    /// whatever it runs, the moment the lease stops being live.
    async fn fence<T>(
        &self,
        what: &str,
        work: impl Future<Output = Result<T, Error>>,
    ) -> Result<T, Error> {
        let ManagedBy { stack, stage } = &self.managed_by;
        self.stacks
            .fenced(stack, stage, &self.presented, what, work)
            .await
    }

    /// Refuses unless the lease is live and belongs to the stack and stage
    /// that manage App `app`. One no stack manages changes under a lease only
    /// through a takeover ([`Claim::check_takeover`]), an admin's included, so
    /// a deploy misled about which App is its own can't touch it.
    async fn check_for(&self, app: &str, managed_by: Option<&ManagedBy>) -> Result<(), Error> {
        access::reach_app(self.scope.as_deref(), app, managed_by)?;
        let Some(managed_by) = managed_by else {
            return Err(Error::Conflict(format!(
                "no stack manages App {app}, so a deploy can't change it; bind it to its stack with `adopt: true` (`alchemy deploy --adopt`), or change it without a Stack lease, as organismctl does"
            )));
        };
        if *managed_by != self.managed_by {
            return Err(Error::Conflict(format!(
                "App {app} is managed by stack {} stage {}, not by stack {} stage {} whose Stack lease was presented",
                managed_by.stack, managed_by.stage, self.managed_by.stack, self.managed_by.stage
            )));
        }
        self.check().await
    }
}

/// What a request that changes an App acts under: the Stack lease it
/// presented, if any, and its API token. Checked before anything is
/// recorded, however long the request waited since it authenticated. The
/// default is organismd's own, which never ends.
#[derive(Clone, Default)]
pub struct Authority {
    claim: Option<Claim>,
    validity: Validity,
}

impl Authority {
    pub fn new(claim: Option<Claim>, validity: Validity) -> Self {
        Self { claim, validity }
    }

    /// The stack and stage whose Stack lease was presented.
    pub fn managed_by(&self) -> Option<&ManagedBy> {
        self.claim.as_ref().map(|claim| &claim.managed_by)
    }

    /// Refuses unless the lease presented, if any, is live and the API token
    /// still stands.
    pub async fn check(&self) -> Result<(), Error> {
        self.fence("the change was checked", async { Ok(()) }).await
    }

    /// Runs `work` under [`Claim::fence`] when the request presented a
    /// lease, and otherwise until its API token ends.
    pub async fn fence<T>(
        &self,
        what: &str,
        work: impl Future<Output = Result<T, Error>>,
    ) -> Result<T, Error> {
        if let Some(claim) = &self.claim {
            return claim.fence(what, work).await;
        }
        tokio::select! {
            biased;
            id = self.validity.clone().ended() => Err(cut_off(&id, what)),
            done = work => done,
        }
    }

    /// Runs [`Claim::check_for`] when the request presented a lease.
    pub async fn check_for(&self, app: &str, managed_by: Option<&ManagedBy>) -> Result<(), Error> {
        match &self.claim {
            Some(claim) => claim.check_for(app, managed_by).await,
            None => self.check().await,
        }
    }

    /// Runs [`Claim::check_takeover`], which needs a presented lease.
    pub async fn check_takeover(
        &self,
        app: &str,
        managed_by: Option<&ManagedBy>,
    ) -> Result<(), Error> {
        match &self.claim {
            Some(claim) => claim.check_takeover(app, managed_by).await,
            None => self.check().await,
        }
    }
}

/// The 409 for work abandoned part-way because its request's API token
/// ended: like a lost lease, and unlike the 401 of a request refused before
/// it did anything, it may follow a change that was already recorded.
fn cut_off(id: &str, what: &str) -> Error {
    Error::Conflict(format!(
        "API token {id} was revoked or expired before {what}"
    ))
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

fn replace_if_version(lease: &StageLease, expected: &UpdateVersion, next: Known) {
    lease.known.send_if_modified(|known| {
        let Known::Held(_, version) = known else {
            return false;
        };
        if version.e_tag != expected.e_tag || version.version != expected.version {
            return false;
        }
        *known = next;
        true
    });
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

fn baseline(path: &Path) -> Path {
    Path::from(format!(
        "{BASELINES}{}",
        path.as_ref().strip_prefix(STATE).expect("State key")
    ))
}

fn state_key(path: &Path) -> String {
    path.as_ref()
        .splitn(5, '/')
        .skip(4)
        .collect::<Vec<_>>()
        .join("/")
}

/// The scope a value at `key` of the stage `path` lies in (a State,
/// baseline or journal path), its stack and stage as their encoded segments.
fn scope<'a>(path: &'a Path, key: &'a str) -> seal::Scope<'a> {
    let mut segments = path.as_ref().split('/').skip(2);
    seal::Scope {
        stack: segments.next().unwrap_or_default(),
        stage: segments.next().unwrap_or_default(),
        key,
    }
}

fn journal_path(stack: &str, stage: &str, id: &str) -> Path {
    Path::from(JOURNAL)
        .join(stack)
        .join(stage)
        .join(format!("{id}.json"))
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
    token::sha256_hex(token.as_bytes())
}

fn new_token() -> anyhow::Result<String> {
    let bytes = token::random::<32>().context("generate a fresh State or Stack lease nonce")?;
    Ok(token::hex(&bytes))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::{Config, Credentials};

    fn stacks() -> Stacks {
        let config =
            Config::parse(r#"{ "bucket": "organism", "budget": { "memoryMb": 4096 } }"#).unwrap();
        let credentials = Credentials {
            access_key_id: "id".into(),
            secret_access_key: "secret".into(),
            session_token: None,
        };
        Stacks::new(Bucket::new(&config, &credentials).unwrap(), None)
    }

    fn known(expires_at: u64) -> Known {
        let version = UpdateVersion {
            e_tag: None,
            version: None,
        };
        let record = LeaseRecord {
            expires_at,
            ..LeaseRecord::default()
        };
        Known::Held(record, version)
    }

    #[test]
    fn a_stage_without_a_live_lease_is_forgotten() {
        let stacks = stacks();
        let live = stacks.stage_lease("shop", "live");
        live.known.send_replace(known(now_ms() + 60_000));
        let live = Arc::downgrade(&live);
        // A request still at work on its stage and stack, with no lease yet.
        let used = stacks.stage_lease("shop", "used");
        let gate = stacks.gate("shop");
        for stage in 0..10_000 {
            let lease = stacks.stage_lease(&format!("stack-{stage}"), "prod");
            lease.known.send_replace(known(0));
            stacks.gate(&format!("stack-{stage}"));
        }
        assert!(stacks.leases.lock().unwrap().entries.len() < 200);
        assert!(stacks.gates.lock().unwrap().entries.len() < 200);
        let kept = |weak: &std::sync::Weak<StageLease>, stage| {
            weak.upgrade()
                .is_some_and(|lease| Arc::ptr_eq(&lease, &stacks.stage_lease("shop", stage)))
        };
        assert!(kept(&live, "live"));
        assert!(kept(&Arc::downgrade(&used), "used"));
        assert!(Arc::ptr_eq(&gate, &stacks.gate("shop")));
    }
}
