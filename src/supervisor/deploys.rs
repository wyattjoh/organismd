//! Writing each App's deploy history (ADR 0031). Nothing here delays a
//! Commit: entries wait in the App's [`Track`] for its one writer.

use std::collections::VecDeque;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use anyhow::Context as _;
use object_store::PutMode;
use serde_json::Value;
use tokio::sync::{Notify, watch};
use tokio::task::JoinHandle;
use tokio_util::sync::CancellationToken;

use super::backoff::Backoff;
use super::{Error, Supervisor, not_found};
use crate::access::{self, Scope};
use crate::app::App;
use crate::bucket::Bucket;
use crate::deploys::{self, Artifacts, Deploy, Document, Source, Unreadable};
use crate::lease;
use crate::registry::{Deployed, Record};
use crate::secrets::commit_sets::SecretBindings;

/// How long one read and write of a history may take.
const ATTEMPT_TIMEOUT: Duration = Duration::from_secs(10);
/// How long the previous Commit's secrets may take to read.
const COMPARE_TIMEOUT: Duration = Duration::from_secs(10);
/// How long pending entries are still written once organismd is stopping.
const STOP_GRACE: Duration = Duration::from_secs(5);

/// Whether a Commit repeats the one before it, and so adds no entry.
pub(super) enum Repeat {
    No,
    Yes,
    /// Only if its secret values are the previous ones.
    Secrets(JoinHandle<bool>),
}

/// Why an entry is written.
enum Cause {
    /// A Commit, over what it replaced.
    Commit { before: Option<Artifacts> },
    /// A restart, in case the Commit it found has no entry.
    Recovery,
}

enum Pending {
    Commit {
        deploy: Box<Deploy>,
        before: Option<Artifacts>,
        repeat: Repeat,
    },
    /// The Commit a restart found, in case its entry was never written.
    Recovery(Box<Deploy>),
}

/// One App incarnation's history as organismd writes it.
#[derive(Default)]
pub(super) struct Track {
    queue: Mutex<VecDeque<Pending>>,
    /// Whether a writer is running; changed only under `queue`'s lock.
    writing: watch::Sender<bool>,
    cancel: CancellationToken,
    /// The generation of the newest entry known to be written.
    written: Mutex<Option<u64>>,
}

/// What a writer needs of the Supervisor.
struct Writer {
    bucket: Bucket,
    app: String,
    created: u64,
    changed: Arc<Notify>,
    stop: CancellationToken,
}

impl Track {
    pub(super) fn written(&self) -> Option<u64> {
        *self.written.lock().unwrap()
    }

    fn push(self: &Arc<Self>, pending: Pending, writer: Writer, tracked: watch::Receiver<()>) {
        let mut queue = self.queue.lock().unwrap();
        if self.cancel.is_cancelled() {
            return;
        }
        queue.push_back(pending);
        if !self.writing.send_replace(true) {
            tokio::spawn(run(self.clone(), writer, tracked));
        }
    }

    /// Refuses further entries and waits for the writer to end.
    async fn close(&self) {
        {
            let _queue = self.queue.lock().unwrap();
            self.cancel.cancel();
        }
        let _ = self.writing.subscribe().wait_for(|writing| !*writing).await;
    }
}

async fn run(track: Arc<Track>, writer: Writer, _tracked: watch::Receiver<()>) {
    tokio::select! {
        biased;
        _ = track.cancel.cancelled() => {}
        _ = writer.bucket.fence().cancelled() => {}
        _ = async {
            writer.stop.cancelled().await;
            tokio::time::sleep(STOP_GRACE).await;
        } => eprintln!(
            "organismd: stopping before App {}'s deploy history was written",
            writer.app
        ),
        // Ends by itself, having said so under the queue's lock.
        () = drain(&track, &writer) => return,
    }
    let mut queue = track.queue.lock().unwrap();
    queue.clear();
    track.writing.send_replace(false);
}

/// Writes the pending entries in order.
async fn drain(track: &Track, writer: &Writer) {
    let mut backoff = Backoff::default();
    let mut failures = 0u64;
    let mut logged = None;
    loop {
        let pending = {
            let mut queue = track.queue.lock().unwrap();
            let Some(pending) = queue.pop_front() else {
                track.writing.send_replace(false);
                return;
            };
            pending
        };
        let (deploy, cause) = match pending {
            Pending::Commit {
                deploy,
                before,
                repeat,
            } => {
                let repeated = match repeat {
                    Repeat::No => false,
                    Repeat::Yes => true,
                    Repeat::Secrets(same) => same.await.unwrap_or(false),
                };
                if repeated {
                    continue;
                }
                (deploy, Cause::Commit { before })
            }
            Pending::Recovery(deploy) => (deploy, Cause::Recovery),
        };
        loop {
            let attempt = attempt(writer, &deploy, &cause);
            let failure = match tokio::time::timeout(ATTEMPT_TIMEOUT, attempt).await {
                Ok(Ok(newest)) => {
                    let mut written = track.written.lock().unwrap();
                    if newest.is_some() && *written != newest {
                        *written = newest;
                        writer.changed.notify_one();
                    }
                    break;
                }
                Ok(Err(Failure::Unreadable(why))) => {
                    eprintln!(
                        "organismd: leaving App {}'s deploy history alone, and not recording a deploy: {why}",
                        writer.app
                    );
                    break;
                }
                Ok(Err(Failure::Store(error))) => error,
                Err(_) => anyhow::anyhow!("timed out"),
            };
            failures += 1;
            let delay = backoff.delay(Duration::ZERO);
            let reason = failure.root_cause().to_string();
            if logged.as_ref() != Some(&reason) || failures.is_power_of_two() {
                eprintln!(
                    "organismd: could not write App {}'s deploy history; retrying: {failure:#}",
                    writer.app
                );
                logged = Some(reason);
            }
            if writer.stop.is_cancelled() {
                tokio::time::sleep(delay.min(Duration::from_secs(1))).await;
            } else {
                tokio::select! {
                    _ = tokio::time::sleep(delay) => {}
                    _ = writer.stop.cancelled() => {}
                }
            }
        }
    }
}

enum Failure {
    Unreadable(Unreadable),
    Store(anyhow::Error),
}

/// Reads the history, adds `deploy` as its `cause` has it and writes it back if
/// it changed. The newest generation the history then holds.
async fn attempt(writer: &Writer, deploy: &Deploy, cause: &Cause) -> Result<Option<u64>, Failure> {
    let path = deploys::path(&writer.app);
    let stored = writer
        .bucket
        .get_versioned(&path)
        .await
        .map_err(Failure::Store)?;
    let (mut document, mode) = match stored {
        Some((bytes, version)) => {
            let document = Document::decode(&bytes).map_err(Failure::Unreadable)?;
            // Entries of an earlier App of this name are dropped.
            let document = match document.created == writer.created {
                true => document,
                false => Document::new(writer.created),
            };
            (document, PutMode::Update(version))
        }
        None => (Document::new(writer.created), PutMode::Create),
    };
    let added = match cause {
        Cause::Commit { before } => document.add(deploy.clone(), before.as_ref()),
        Cause::Recovery => document.recover(deploy.clone()),
    };
    if added {
        writer
            .bucket
            .put_conditional(&path, document.encode(), mode)
            .await
            .map_err(Failure::Store)?;
    }
    Ok(document.newest_generation())
}

impl Supervisor {
    /// Whether Committing `commit` with `secrets` to `app` repeats
    /// `fallback`'s. Secret sets get fresh ids, so their values are compared,
    /// read now, before the Commit prunes them, and without delaying it.
    pub(super) fn deploy_repeat(
        self: &Arc<Self>,
        fallback: &Record,
        app: &App,
        commit: &Deployed,
        secrets: &SecretBindings,
    ) -> Repeat {
        let same =
            |before: Option<Value>, after: Option<Value>| before.is_some() && before == after;
        let value = |value: serde_json::Result<Value>| value.ok();
        if fallback.migration_error.is_some()
            || !same(
                value(serde_json::to_value(&fallback.deployed)),
                value(serde_json::to_value(Some(commit))),
            )
            || !same(
                value(serde_json::to_value(&fallback.app)),
                value(serde_json::to_value(app)),
            )
            || fallback.secret_set.is_none() != secrets.is_empty()
        {
            return Repeat::No;
        }
        if secrets.is_empty() {
            return Repeat::Yes;
        }
        let new = value(serde_json::to_value(secrets));
        let supervisor = self.clone();
        let record = fallback.clone();
        Repeat::Secrets(tokio::spawn(async move {
            let load = supervisor.load_workerd_secrets(&record);
            let Ok(Ok(previous)) = tokio::time::timeout(COMPARE_TIMEOUT, load).await else {
                return false;
            };
            same(value(serde_json::to_value(&previous)), new)
        }))
    }

    /// Queues the entry of the Commit `record` acknowledged over `fallback`.
    pub(super) fn record_deploy(
        &self,
        fallback: &Record,
        record: &Record,
        source: Option<Source>,
        repeat: Repeat,
    ) {
        let track = (self.apps.lock().unwrap().get(&record.app.name))
            .filter(|entry| entry.created == record.created)
            .map(|entry| entry.deploys.clone());
        if let Some(track) = track {
            let pending = Pending::Commit {
                deploy: Box::new(Deploy {
                    source,
                    ..Deploy::of(record, lease::now_ms())
                }),
                before: deploys::artifacts(fallback),
                repeat,
            };
            self.push_deploy(&track, record, pending);
        }
    }

    /// Queues a check, at restore, that `record`'s Commit is in its history.
    pub(super) fn check_deploys(&self, record: &Record, track: &Arc<Track>) {
        if record.is_workerd() && record.deployed.is_some() && !record.deleting {
            let deploy = Box::new(Deploy::of(record, lease::now_ms()));
            self.push_deploy(track, record, Pending::Recovery(deploy));
        }
    }

    fn push_deploy(&self, track: &Arc<Track>, record: &Record, pending: Pending) {
        let writer = Writer {
            bucket: self.bucket.clone(),
            app: record.app.name.clone(),
            created: record.created,
            changed: self.changed.clone(),
            stop: self.cleanup_stop.clone(),
        };
        track.push(pending, writer, self.workerd_tasks.subscribe());
    }

    /// Ends the App's writer and deletes its history.
    pub(super) async fn delete_deploys(&self, name: &str) -> anyhow::Result<()> {
        let track = (self.apps.lock().unwrap().get(name)).map(|entry| entry.deploys.clone());
        if let Some(track) = track {
            track.close().await;
        }
        self.bucket
            .delete(deploys::path(name).as_ref())
            .await
            .with_context(|| format!("delete App {name}'s deploy history"))
    }

    /// The App's deploys, newest first, refused to a deploy token whose
    /// `scope` doesn't reach the App.
    pub async fn deploys(&self, name: &str, scope: Option<&Scope>) -> Result<Vec<Deploy>, Error> {
        let created = {
            let apps = self.apps.lock().unwrap();
            let entry = apps.get(name).ok_or_else(|| not_found(name))?;
            access::reach_app(scope, name, entry.managed_by.as_ref())?;
            entry.created
        };
        let what = || format!("App {name}'s deploy history is unreadable");
        let stored = (self.bucket.get_path(&deploys::path(name)).await)
            .with_context(what)
            .map_err(Error::Internal)?;
        let Some(bytes) = stored else {
            return Ok(Vec::new());
        };
        let document = Document::decode(&bytes)
            .with_context(what)
            .map_err(Error::Internal)?;
        Ok(match document.created == created {
            true => document.entries,
            false => Vec::new(),
        })
    }
}
