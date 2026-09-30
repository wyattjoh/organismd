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
//! A Stack lease names a TTL and an expiry, and runs out on its own unless
//! its holder renews it. While organismd holds the Bucket lease it is the
//! bucket's only writer, so it checks Stack leases itself: every state write
//! holds `transitions` shared and checks the lease its caller presents, and
//! taking, renewing or releasing a lease holds it exclusively, so no lease
//! changes hands under a write in flight. A write that hasn't landed by the
//! time its lease expires is abandoned. Lease records and resource state are
//! written with conditional writes, so a write that races something else
//! writing the same object fails instead of overwriting it.

use std::io::Read as _;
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
use tokio::sync::RwLock;

use crate::bucket::Bucket;
use crate::lease::{self, now_ms};
use crate::supervisor::Error;

const STATE: &str = "_organism/state";
const LEASES: &str = "_organism/stack-leases";

/// How long a Stack lease lasts when its taker names no TTL.
pub const DEFAULT_TTL: Duration = Duration::from_secs(60);
/// The longest TTL a Stack lease may have, so a crashed deploy never blocks
/// its stack and stage for long.
pub const MAX_TTL: Duration = Duration::from_secs(3600);

/// How many resources [`Stacks::replaced`] reads at once.
const READ_CONCURRENCY: usize = 16;

/// A Stack lease as it is stored.
#[derive(Deserialize, Serialize)]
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
    /// Held shared by state writes and exclusively by Stack lease changes.
    transitions: RwLock<()>,
}

impl Stacks {
    pub fn new(bucket: Bucket) -> Self {
        Self {
            bucket,
            transitions: RwLock::new(()),
        }
    }

    pub async fn stacks(&self) -> Result<Vec<String>, Error> {
        self.children(&Path::from(STATE)).await
    }

    pub async fn stages(&self, stack: &str) -> Result<Vec<String>, Error> {
        valid("stack", stack)?;
        self.children(&Path::from(STATE).join(stack)).await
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
        listed
            .iter()
            .filter_map(|meta| meta.location.filename())
            .filter_map(|name| name.strip_suffix(".json"))
            .map(decode)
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
        let body = serde_json::to_vec(value)
            .context("encode the state")
            .map_err(Error::Internal)?;
        self.write(stack, stage, token, self.put(&path, body)).await
    }

    pub async fn delete(
        &self,
        stack: &str,
        stage: &str,
        fqn: &str,
        token: Option<&str>,
    ) -> Result<(), Error> {
        let path = resource(stack, stage, fqn)?;
        self.write(stack, stage, token, self.remove(&path)).await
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
        let body = serde_json::to_vec(value)
            .context("encode the output")
            .map_err(Error::Internal)?;
        self.write(stack, stage, token, self.put(&path, body)).await
    }

    /// Deletes a stage's state, which needs its Stack lease. Deleting a whole
    /// stack spans every stage's lease, so it is refused while any of them is
    /// held, except by the lease `token` names, and no lease can be taken
    /// while it runs.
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
        let _exclusive = self.transitions.write().await;
        let leases: Vec<_> = self
            .bucket
            .store()
            .list(Some(&Path::from(LEASES).join(stack)))
            .try_collect()
            .await
            .context("list the stack's leases")
            .map_err(Error::Internal)?;
        for meta in leases {
            let Some((record, _)) = self.read_lease(&meta.location).await? else {
                continue;
            };
            let Some(remaining) = record.remaining() else {
                continue;
            };
            if token.is_some_and(|token| digest(token) == record.token) {
                continue;
            }
            let stage = meta
                .location
                .filename()
                .and_then(|name| name.strip_suffix(".json"))
                .map(decode)
                .transpose()?
                .unwrap_or_default();
            return Err(held_by(stack, &stage, &record, remaining));
        }
        self.bucket
            .delete_under(&Path::from(STATE).join(stack))
            .await
            .with_context(|| format!("delete stack {stack}"))
            .map_err(Error::Internal)?;
        Ok(())
    }

    /// Takes the Stack lease, or refuses while another deploy holds it.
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
        let _exclusive = self.transitions.write().await;
        let mode = match self.read_lease(&path).await? {
            None => PutMode::Create,
            Some((record, version)) => {
                if let Some(remaining) = record.remaining() {
                    return Err(held_by(stack, stage, &record, remaining));
                }
                PutMode::Update(version)
            }
        };
        let token = new_token()?;
        let record = LeaseRecord {
            token: digest(&token),
            holder,
            ttl_seconds,
            expires_at: now_ms() + ttl.as_millis() as u64,
        };
        self.write_lease(stack, stage, &path, &record, mode).await?;
        Ok(grant(token, record))
    }

    /// Pushes the lease's expiry a full TTL out. Refused once it has expired.
    pub async fn renew(
        &self,
        stack: &str,
        stage: &str,
        token: Option<&str>,
    ) -> Result<Grant, Error> {
        let path = lease_path(stack, stage)?;
        let _exclusive = self.transitions.write().await;
        let (record, version, _) = self.held(stack, stage, &path, token).await?;
        let record = LeaseRecord {
            expires_at: now_ms() + record.ttl_seconds * 1000,
            ..record
        };
        self.write_lease(stack, stage, &path, &record, PutMode::Update(version))
            .await?;
        let token = token.expect("a held lease was presented").to_string();
        Ok(grant(token, record))
    }

    /// Hands the lease back, so the next deploy can take it at once.
    pub async fn release(
        &self,
        stack: &str,
        stage: &str,
        token: Option<&str>,
    ) -> Result<(), Error> {
        let path = lease_path(stack, stage)?;
        let _exclusive = self.transitions.write().await;
        self.held(stack, stage, &path, token).await?;
        // Nothing else changes a lease while `transitions` is held exclusively.
        self.remove(&path).await.map_err(Error::Internal)?;
        Ok(())
    }

    /// Runs a state write for the stage only if `token` names its live Stack
    /// lease, and abandons it if the lease expires before it lands.
    async fn write<T>(
        &self,
        stack: &str,
        stage: &str,
        token: Option<&str>,
        write: impl Future<Output = anyhow::Result<T>>,
    ) -> Result<T, Error> {
        let path = lease_path(stack, stage)?;
        let _shared = self.transitions.read().await;
        let (_, _, remaining) = self.held(stack, stage, &path, token).await?;
        let written = tokio::time::timeout(remaining, write)
            .await
            .map_err(|_| {
                Error::Conflict(format!(
                    "the Stack lease of stack {stack} stage {stage} expired before the write landed; renew it more often"
                ))
            })?;
        written.map_err(|error| match conflict(&error) {
            true => Error::Conflict(format!(
                "the state of stack {stack} stage {stage} changed while it was being written; try again"
            )),
            false => Error::Internal(error),
        })
    }

    /// The live lease `token` names, its version, and how long it has left.
    async fn held(
        &self,
        stack: &str,
        stage: &str,
        path: &Path,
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
        let Some((record, version)) = self.read_lease(path).await? else {
            return Err(refuse("nobody holds its Stack lease"));
        };
        if record.token != digest(token) {
            return Err(match record.remaining() {
                Some(remaining) => held_by(stack, stage, &record, remaining),
                None => refuse("the presented token is not its Stack lease's"),
            });
        }
        let Some(remaining) = record.remaining() else {
            return Err(refuse("its Stack lease expired"));
        };
        Ok((record, version, remaining))
    }

    /// The lease at `path` with its version, or `None` when there is none. An
    /// unreadable lease can't name a live holder, so it reads as expired.
    async fn read_lease(&self, path: &Path) -> Result<Option<(LeaseRecord, UpdateVersion)>, Error> {
        let result = match self.bucket.store().get(path).await {
            Err(object_store::Error::NotFound { .. }) => return Ok(None),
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
        Ok(Some((record, version)))
    }

    async fn write_lease(
        &self,
        stack: &str,
        stage: &str,
        path: &Path,
        record: &LeaseRecord,
        mode: PutMode,
    ) -> Result<(), Error> {
        let body = serde_json::to_vec(record).expect("a lease record serializes");
        let options = PutOptions {
            mode,
            ..PutOptions::default()
        };
        let written = lease::guard(self.bucket.fence(), async {
            self.bucket
                .store()
                .put_opts(path, PutPayload::from(body), options)
                .await?;
            Ok(())
        })
        .await;
        written.map_err(|error| match conflict(&error) {
            true => Error::Conflict(format!(
                "another deploy took the Stack lease of stack {stack} stage {stage} first"
            )),
            false => Error::Internal(error.context("write the Stack lease")),
        })
    }

    /// Writes `body` at `path` only if the object is still the version just
    /// read, or still absent.
    async fn put(&self, path: &Path, body: Vec<u8>) -> anyhow::Result<()> {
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
        let value = serde_json::from_slice(&body)
            .with_context(|| format!("parse {path}"))
            .map_err(Error::Internal)?;
        Ok(Some(value))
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

fn new_token() -> Result<String, Error> {
    let mut bytes = [0; 32];
    std::fs::File::open("/dev/urandom")
        .and_then(|mut random| random.read_exact(&mut bytes))
        .context("generate a Stack lease token")
        .map_err(Error::Internal)?;
    Ok(bytes.iter().map(|byte| format!("{byte:02x}")).collect())
}
