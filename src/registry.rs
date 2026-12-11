//! The Registry: one record per App under `_organism/apps/` in the bucket,
//! so a restarted daemon, or a fresh host, can rebuild the Organism from the
//! bucket alone (ADR 0006).

use anyhow::Context;
use futures::TryStreamExt;
use object_store::path::Path;
use object_store::{ObjectStore, ObjectStoreExt as _, PutMode, UpdateVersion};
use serde::{Deserialize, Serialize};
use tokio_util::sync::CancellationToken;

use std::collections::BTreeMap;

use crate::app::{App, ManagedBy};
use crate::bucket::Bucket;
use crate::supervisor::{CommitSecrets, CommitWorker};

/// `_` never appears in an App name, so no Prefix collides with this one.
const APPS: &str = "_organism/apps";

/// Which runtime owns an App. Missing values are legacy records and are never
/// treated as workerd records without an explicit migration.
#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub enum Runtime {
    /// An explicitly classified legacy runtime during migration.
    Celld,
    Workerd,
}

/// One App's record.
#[derive(Clone, Deserialize, Serialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct Record {
    pub app: App,
    /// Runtime stamped when the App is created. `None` means a legacy record
    /// that requires the explicit INFRA-459 migration.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub runtime: Option<Runtime>,
    /// The stack and stage that manage the App, kept beside its `owner`.
    /// Set on create, and changed only by a takeover.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub managed_by: Option<ManagedBy>,
    /// The owner the App had before its last takeover (a `PATCH` with
    /// `adopt`), if one took it over.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub previous_owner: Option<String>,
    /// Durable Object namespace keys held by this App, including retired classes.
    /// Keys are assigned and updated together with the App Config's Version.
    #[serde(
        default,
        skip_serializing_if = "crate::app_config::ClassKeys::is_empty"
    )]
    pub class_keys: crate::app_config::ClassKeys,
    /// The Version of the App's last Commit.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub version: Option<String>,
    /// The Artifact the App's last Commit deployed as that Version; `None`
    /// when the Version was adopted from what celld serves instead.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub artifact: Option<String>,
    /// How that Commit deployed `artifact` with its other members, so a
    /// later Commit cut short between its first and last deploy can be
    /// rolled back to it; `None` beside an adopted Version, and in records
    /// written before an App could have several Workers.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub deployed: Option<Deployed>,
    /// The script a Commit under way ends on, when it isn't the one
    /// `deployed` ends on, such as an App's first router: written before
    /// that Commit's first deploy, so a restore finding the selector short
    /// of it rolls the Commit back rather than adopt half of it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub committing: Option<String>,
    /// Set before changing a selector to or from a gated Commit. A restore
    /// must roll it back, never adopt the selector without its policy. Older
    /// readers refuse this record instead of starting an unverified Node.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub access_commit_pending: bool,
    /// Why the D1 migrations of the App's first Commit failed: it kept the
    /// new Version, having no earlier Commit to roll back to, until a later
    /// Commit succeeds (ADR 0020).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub migration_error: Option<String>,
    /// The App is rolling back onto `deployed`, its previous Commit, after a
    /// later Commit's D1 migrations failed while the Fleet serves that later
    /// Commit; a restore finding it rolls back again before the App's Node
    /// starts (ADR 0020).
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub rolling_back: bool,
    /// Identifies this incarnation of the App across restarts, so work begun
    /// for an App that was since deleted and created again never applies to
    /// the new one.
    #[serde(default)]
    pub created: u64,
    /// The generation of the App's Node, which names it
    /// (`<app>.<generation>`) and its data directory. A crash restart and a
    /// Commit keep it; only a Roll moves it on.
    pub generation: u64,
    /// The loopback public port of the App's Node, so a restarted daemon
    /// starts the Node on it again unless something else took it.
    pub port: u16,
    /// A tombstone: the App's delete began, so a restarted daemon finishes
    /// it instead of starting the App's Nodes against a half-deleted Prefix.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub deleting: bool,
    /// The App's delete finished. The record stays, so no Registry object
    /// ever becomes absent again once written, and a create abandoned in
    /// flight, conditional on the object's absence, can never land later.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub deleted: bool,
    /// Fresh on every write, so no write, not even one restoring an earlier
    /// record, recreates an earlier ETag that a write abandoned in flight
    /// could still match.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub nonce: String,
    /// The version the record was read at, when [`Registry::load`] read it;
    /// never stored.
    #[serde(skip)]
    pub stored: Option<UpdateVersion>,
}

/// What one Commit deployed: its Workers in deploy order, a router last,
/// the vars it added to each, and the vars it put an App token in, if it
/// issued one. The token itself is never kept; a rollback issues a fresh
/// one.
#[derive(Clone, Deserialize, Serialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct Deployed {
    pub workers: Vec<CommitWorker>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub vars: BTreeMap<String, String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub secrets: Option<CommitSecrets>,
    /// The script of the Worker that serves the Hosts naming no Worker,
    /// where every Worker deploys under its own script; `None` only in a
    /// legacy record, whose Primary Worker deployed under the App's name
    /// (REGISTRY-COMPAT (ADR 0013): make it required once no record lacks it).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub default_script: Option<String>,
}

impl Record {
    fn encode(&self) -> Vec<u8> {
        serde_json::to_vec_pretty(self).expect("a Registry record serializes")
    }
}

#[derive(Clone)]
pub struct Registry {
    /// Fenced by the Bucket lease; every write runs under its fence.
    bucket: Bucket,
}

impl Registry {
    /// The fence every bucket write of organismd's runs under.
    pub fn fence(&self) -> &CancellationToken {
        self.bucket.fence()
    }

    pub fn new(bucket: Bucket) -> Self {
        Self { bucket }
    }

    /// Writes the App's record, with a fresh nonce, only if the stored one
    /// is still `version`, or, with `None`, still the one read just before,
    /// and returns the new record's version. A write abandoned in flight that
    /// lands late then finds the record changed and fails instead of
    /// overwriting it.
    pub async fn put(
        &self,
        record: &Record,
        version: Option<UpdateVersion>,
    ) -> anyhow::Result<UpdateVersion> {
        let name = &record.app.name;
        let path = record_path(name);
        let body = Record {
            nonce: nonce()?,
            ..record.clone()
        }
        .encode();
        let written = async {
            let mode = match version {
                Some(version) => PutMode::Update(version),
                None => self.bucket.mode_for(&path).await?,
            };
            self.bucket.put_conditional(&path, body, mode).await
        };
        written
            .await
            .with_context(|| format!("write App {name} to the Registry"))
    }

    /// The App's record as stored, if there is one that reads as a record.
    pub async fn get(&self, name: &str) -> anyhow::Result<Option<Record>> {
        let body = (self.bucket.get_path(&record_path(name)).await)
            .with_context(|| format!("read App {name} from the Registry"))?;
        Ok(body.and_then(|body| serde_json::from_slice(&body).ok()))
    }

    /// Every record in the Registry. A record that no longer reads as a valid
    /// App is reported and skipped, so one bad record can't keep the rest of
    /// the Organism down.
    pub async fn load(&self) -> anyhow::Result<Vec<Record>> {
        let store = self.bucket.store();
        let records: Vec<_> = store
            .list(Some(&Path::from(APPS)))
            .try_collect()
            .await
            .context("list the Registry")?;
        let mut apps = Vec::with_capacity(records.len());
        for record in records {
            let read = async {
                let read = store.get(&record.location).await?;
                let stored = UpdateVersion {
                    e_tag: read.meta.e_tag.clone(),
                    version: read.meta.version.clone(),
                };
                Ok::<_, object_store::Error>((read.bytes().await?, stored))
            };
            let (body, stored) = read
                .await
                .with_context(|| format!("read {}", record.location))?;
            let parsed = serde_json::from_slice::<Record>(&body)
                .map_err(|error| error.to_string())
                .and_then(|parsed| {
                    // A key organism now refuses is kept, with a warning.
                    let (app, warnings) = parsed.app.restored()?;
                    crate::app::log_warnings(&warnings);
                    match record_path(&app.name) == record.location {
                        true => Ok(Record {
                            app,
                            stored: Some(stored),
                            ..parsed
                        }),
                        false => Err(format!("it names App {}", app.name)),
                    }
                });
            match parsed {
                Ok(parsed) => apps.push(parsed),
                Err(error) => {
                    eprintln!(
                        "organismd: skipping Registry record {}: {error}",
                        record.location
                    );
                }
            }
        }
        Ok(apps)
    }
}

fn nonce() -> anyhow::Result<String> {
    let bytes = crate::token::random::<16>().context("generate a Registry record nonce")?;
    Ok(crate::token::hex(&bytes))
}

fn record_path(name: &str) -> Path {
    Path::from(format!("{APPS}/{name}.json"))
}
