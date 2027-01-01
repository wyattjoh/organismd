//! An App stopped for a copy of a class's Durable Objects, and the mark in its
//! Registry record that says so. The mark is there from before the App stops
//! until no Instance that copies can run, so an organismd that finds it starts
//! nothing beside one that outlived the organismd before.

mod admit;
mod class;
mod discard;
mod export;
mod facets;
mod import;
mod launch;
mod list;
mod run;

pub(crate) use admit::{Destination, Staged, free_space, imports_dir};

use std::sync::Arc;
use std::time::Duration;

use serde::Serialize;
use tokio::sync::watch;

use super::workerd_instance::WorkerdInstance;
use super::{Deletion, Entry, Error, Supervisor, check_incarnation, not_found};
use crate::app_config::ClassId;
use crate::layout;
use crate::registry::{CopyOperation, Copying, Record, Writing};
use crate::state::Authority;

/// How often the leases of an interrupted copy's Instance are read.
const LEASE_INTERVAL: Duration = Duration::from_secs(5);

/// A copy the App is stopped for.
pub(super) struct CopyState {
    pub mark: Copying,
    /// How far this organismd's own copy is.
    pub progress: Option<Progress>,
    /// Why an Instance that copies may still run though organismd runs none.
    /// Until that is settled the App is neither started nor deleted.
    pub held: Option<String>,
    /// Why an import ended that had begun to write. None runs any more, but
    /// not every object is whole, so the App is only deleted, or the import
    /// repeated or discarded.
    pub failed: Option<String>,
    /// The copier of that import, if this organismd ran it. workerd may have
    /// died holding objects, which the next copier has to wait for.
    pub last: Option<Arc<WorkerdInstance>>,
}

/// What the App's view says of it.
#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub struct CopyView {
    class: ClassId,
    operation: CopyOperation,
    #[serde(flatten)]
    progress: Option<Progress>,
    #[serde(flatten)]
    failed: Option<Failed>,
}

/// An import that ended before it was complete.
#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct Failed {
    failed: String,
    objects: u64,
    /// How many are whole at least.
    objects_done: u64,
}

/// How far a copy is.
#[derive(Clone, Default, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Progress {
    phase: Phase,
    /// How many objects the phase goes through, once they are counted.
    objects: u64,
    objects_done: u64,
    /// The bytes of objects sent.
    bytes: u64,
}

#[derive(Clone, Copy, Debug, Default, Serialize)]
#[serde(rename_all = "camelCase")]
enum Phase {
    /// The App still serves.
    #[default]
    Preparing,
    Stopping,
    /// The copier is being started.
    Opening,
    /// What an import will write is tried, in an object that keeps nothing.
    Rehearsing,
    /// Each object is looked at: an export starts its file with the exact
    /// count, and an import may find data that it would overwrite.
    Inspecting,
    Exporting,
    /// Objects change from here on, whatever the client does.
    Writing,
    /// A discard empties the objects that the import left half written.
    Emptying,
    /// The copier is being stopped, and the App started again.
    Finishing,
}

/// Why App `name` is neither started nor deleted.
fn held(name: &str, mark: &Copying, why: &str) -> String {
    format!(
        "App {name} stays stopped, because the Instance that copied its {} objects may still run: {why}",
        mark.class.class_name
    )
}

impl CopyState {
    /// A copy that an earlier organismd did not finish, as its `mark` says.
    pub fn interrupted(name: &str, mark: Copying) -> Self {
        let held = Some(held(name, &mark, "its lease has not been checked yet"));
        Self {
            mark,
            progress: None,
            held,
            failed: None,
            last: None,
        }
    }

    pub fn view(&self) -> CopyView {
        let failed = self.failed().map(|(why, writing)| Failed {
            failed: why.to_owned(),
            objects: writing.objects,
            objects_done: writing.done,
        });
        CopyView {
            class: self.mark.class.clone(),
            operation: self.mark.operation,
            progress: self.progress.clone().filter(|_| failed.is_none()),
            failed,
        }
    }

    /// Why the import failed and how far it came, once no Instance that
    /// copies can run.
    fn failed(&self) -> Option<(&str, &Writing)> {
        let why = self.failed.as_ref().filter(|_| self.held.is_none())?;
        Some((why, self.mark.unfinished()?))
    }

    /// Why App `name` takes no change but of its memory limit or `protect` and isn't
    /// started, after an import that failed.
    pub fn refusal(&self, name: &str) -> Option<String> {
        let (why, writing) = self.failed()?;
        Some(format!(
            "App {name} stays stopped: an import of its {} objects ended after at least {} of {}: {why}. Run the same import again, or `organismctl do {name} discard`.",
            self.mark.class.class_name, writing.done, writing.objects
        ))
    }
}

/// An App that restore leaves to the end of its copy.
pub(super) struct Interrupted {
    name: String,
    created: u64,
    /// Keeps a stop waiting until the task has ended.
    tracked: watch::Receiver<()>,
}

impl Supervisor {
    /// Decides, as restore tracks `entry`, whether a copy has to be finished
    /// before the App can start. The caller holds the `apps` lock, which a
    /// stop takes too, so none misses the task.
    pub(super) fn awaits_copier(&self, entry: &Entry) -> Option<Interrupted> {
        if entry.copying.is_none() || self.refuse_while_closing().is_err() {
            return None;
        }
        Some(Interrupted {
            name: entry.app.name.clone(),
            created: entry.created,
            tracked: self.workerd_tasks.subscribe(),
        })
    }

    /// Finishes each copy and starts its App, in a task of its own.
    pub(super) fn finish_copies(self: &Arc<Self>, interrupted: Vec<Interrupted>) {
        for app in interrupted {
            let supervisor = self.clone();
            tokio::spawn(async move {
                let Interrupted {
                    name,
                    created,
                    tracked: _tracked,
                } = app;
                if supervisor.finish_interrupted_copy(&name, created).await {
                    supervisor.restore_workerd(name, created).await;
                }
            });
        }
    }

    /// Waits until no Instance can run that an earlier organismd left copying,
    /// and then clears the mark, unless it is of an import that began to write:
    /// that one is kept, and the App with it. Returns whether the App may
    /// start. Holds the App's Roll lock meanwhile.
    pub(super) async fn finish_interrupted_copy(&self, name: &str, created: u64) -> bool {
        let finish = async {
            let lock = self.copied_entry(name, created, |entry| entry.roll_lock.clone())?;
            let _rolling = lock.lock().await;
            while let Some(why) = self.copier_may_run(name).await {
                self.hold_copy(name, created, &why)?;
                tokio::select! {
                    () = self.cleanup_stop.cancelled() => return Ok(false),
                    () = tokio::time::sleep(LEASE_INTERVAL) => {}
                }
            }
            let mark = self.copied_entry(name, created, |entry| {
                (entry.copying.as_ref()).map(|copy| copy.mark.clone())
            })?;
            match mark {
                Some(mark) if mark.unfinished().is_some() => {
                    self.fail_copy(name, created, "organismd stopped meanwhile")?;
                    return Ok(false);
                }
                // It changed nothing, so the App's data is whole.
                Some(mark) if mark.operation == CopyOperation::Import => {
                    self.delete_rehearsal(name).await;
                }
                Some(_) => {}
                None => return Ok(true),
            }
            if let Err(error) = self.clear_copy_mark(name, created).await {
                eprintln!(
                    "organismd: could not clear the copy mark of App {name}, which its next start tries again: {}",
                    error.message()
                );
            }
            Ok::<_, Error>(true)
        };
        matches!(self.until_stopped(finish).await, Some(Ok(true)))
    }

    /// Why an Instance of the App may still run, as far as its leases tell.
    async fn copier_may_run(&self, name: &str) -> Option<String> {
        let looked = async {
            let credentials = self.storage.credentials();
            let bucket = credentials.prefix_bucket(name, &self.bucket)?;
            // No Instance holds a lease in a bucket that is gone.
            if credentials.bucket(name).is_some() && bucket.missing().await? {
                return Ok(None);
            }
            layout::may_run(&bucket, name, &self.cleanup_stop).await
        };
        (looked.await).unwrap_or_else(|error| Some(format!("its leases can't be read: {error}")))
    }

    /// Shows `why` as the reason the App is held.
    fn hold_copy(&self, name: &str, created: u64, why: &str) -> Result<(), Error> {
        let changed = self.copied_entry(name, created, |entry| {
            let copy = entry.copying.as_mut()?;
            let reason = held(name, &copy.mark, why);
            let changed = copy.held.as_ref() != Some(&reason);
            copy.held = Some(reason.clone());
            changed.then_some(reason)
        })?;
        if let Some(reason) = changed {
            eprintln!("organismd: {reason}");
            self.changed.notify_one();
        }
        Ok(())
    }

    /// Leaves the App stopped and marked after an import that had begun to
    /// write, for `why` unless an earlier reason is known. Call it only once
    /// no Instance that copies can run, or [`Supervisor::hold_copy`] next.
    fn fail_copy(&self, name: &str, created: u64, why: &str) -> Result<(), Error> {
        let reason = self.copied_entry(name, created, |entry| {
            let copy = entry.copying.as_mut()?;
            copy.held = None;
            copy.progress = None;
            copy.failed.get_or_insert_with(|| why.to_owned());
            copy.refusal(name)
        })?;
        if let Some(reason) = reason {
            eprintln!("organismd: {reason}");
        }
        self.changed.notify_one();
        Ok(())
    }

    /// Refuses a DELETE that waited for the App's copy, once the Instance it
    /// left may still run and write the Prefix. The caller holds the Roll lock.
    pub(super) fn refuse_held_delete(&self, name: &str) -> Result<(), Error> {
        let mut apps = self.apps.lock().unwrap();
        let Some(entry) = apps.get_mut(name) else {
            return Ok(());
        };
        let Some(reason) = entry.copying.as_ref().and_then(|copy| copy.held.clone()) else {
            return Ok(());
        };
        entry.deletion = Deletion::Live;
        entry.operators.send_replace(false);
        drop(apps);
        self.changed.notify_one();
        self.publish_services();
        Err(Error::Conflict(reason))
    }

    /// Records the mark of the copy its entry already names, before the App
    /// is stopped for it. Unless the bucket acknowledged it there is no copy:
    /// the entry and the record are as they were, the record at the latest
    /// once its next write repairs it. The caller holds the App's Roll lock,
    /// and supervises the App again if it isn't running: a crash restart that
    /// came due during the copy has given up.
    pub(super) async fn write_copy_mark(
        &self,
        name: &str,
        created: u64,
        authority: &Authority,
    ) -> Result<(), Error> {
        let (marked, cleared) = self.copy_records(name, created)?;
        let written = self.write_record(&marked, authority, cleared).await;
        if written.is_err() {
            self.copied_entry(name, created, |entry| entry.copying = None)?;
            self.changed.notify_one();
        }
        written.map(drop)
    }

    /// Records that the import begins to write. Only once this returned `Ok`,
    /// and so the bucket acknowledged it, may an object change: after an error
    /// the mark is as it was, in the bucket at the latest once the record's
    /// next write repairs it. The caller holds the App's Roll lock.
    async fn record_writing(
        &self,
        name: &str,
        created: u64,
        writing: Writing,
        authority: &Authority,
    ) -> Result<(), Error> {
        let (before, _) = self.copy_records(name, created)?;
        let mut marked = before.clone();
        let mark = (marked.copying.as_mut()).ok_or_else(|| not_found(name))?;
        mark.writing = Some(writing);
        let copying = marked.copying.clone();
        self.write_record(&marked, authority, before).await?;
        self.copied_entry(name, created, |entry| {
            if let (Some(copy), Some(mark)) = (&mut entry.copying, copying) {
                copy.mark = mark;
            }
        })
    }

    /// Takes note that `done` objects of the import are whole. The record
    /// hears of it from [`Supervisor::record_written`].
    fn count_written(&self, name: &str, created: u64, done: u64) -> Result<(), Error> {
        self.copied_entry(name, created, |entry| {
            let writing = (entry.copying.as_mut()).and_then(|copy| copy.mark.writing.as_mut());
            if let Some(writing) = writing {
                writing.done = done;
            }
        })
    }

    /// Writes the mark as the entry has it. Should that fail, the record holds
    /// a lower count until its next write repairs it, which is as true. The
    /// caller holds the App's Roll lock.
    async fn record_written(&self, name: &str, created: u64) -> Result<(), Error> {
        let (marked, _) = self.copy_records(name, created)?;
        (self.write_record(&marked, &Authority::default(), marked.clone()))
            .await
            .map(drop)
    }

    /// Ends the App's copy, whatever becomes of the write that clears its
    /// mark: a failed one is repaired with the cleared record, which every
    /// start does first ([`Supervisor::finish_repair`]), so none brings the
    /// mark back. Call it only once no Instance that copies can run, and with
    /// the App's Roll lock held.
    pub(super) async fn clear_copy_mark(&self, name: &str, created: u64) -> Result<(), Error> {
        let (_, cleared) = self.copy_records(name, created)?;
        // What an earlier write left to restore may hold the mark.
        if let Some(pending) = self.unrepaired.lock().unwrap().get_mut(name) {
            pending.clone_from(&cleared);
        }
        let written = self
            .write_record(&cleared, &Authority::default(), cleared.clone())
            .await;
        self.copied_entry(name, created, |entry| entry.copying = None)?;
        self.changed.notify_one();
        written.map(drop)
    }

    /// The App's record with its copy mark, and without.
    fn copy_records(&self, name: &str, created: u64) -> Result<(Record, Record), Error> {
        let marked = self.copied_entry(name, created, |entry| Record {
            // A DELETE that waits for the Roll lock writes its tombstone itself.
            deleting: false,
            ..entry.record()
        })?;
        let cleared = Record {
            copying: None,
            ..marked.clone()
        };
        Ok((marked, cleared))
    }

    /// Runs `read` on the entry of the incarnation `created`, which
    /// [`Supervisor::live_entry`] refuses during a copy.
    fn copied_entry<T>(
        &self,
        name: &str,
        created: u64,
        read: impl FnOnce(&mut Entry) -> T,
    ) -> Result<T, Error> {
        let mut apps = self.apps.lock().unwrap();
        let entry = apps.get_mut(name).ok_or_else(|| not_found(name))?;
        check_incarnation(name, created, entry.created)?;
        Ok(read(entry))
    }
}

#[cfg(test)]
mod tests;
