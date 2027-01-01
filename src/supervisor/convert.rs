//! Converts the stored data of each restored App that is in layout 1 when
//! organismd needs layout 2, in the background, and then starts the App
//! (ADR 0033). [`crate::layout`] holds the steps in the App's Prefix.

use std::collections::BTreeSet;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use anyhow::anyhow;
use tokio::sync::{Semaphore, watch};

use super::{Backoff, Deletion, Entry, Error, Supervisor, legacy_refusal};
use crate::layout::{self, Report};
use crate::registry::{Layout, Record};
use crate::state::Authority;

/// How many Apps convert at once.
const AT_ONCE: usize = 4;
/// How long a stop waits for the requests under way. A later start repeats
/// what they did not finish.
const STOP_GRACE: Duration = Duration::from_secs(5);

/// The record's layout from before the first change to the App's Prefix until
/// the last is checked.
const MARKER: Layout = Layout {
    number: 1,
    converting_to: Some(2),
};

/// Whether an App in `layout` is converted where `needed` is needed: layout 1
/// to 2, from its start or from where a run was cut short.
fn converts(layout: Layout, needed: u32) -> bool {
    needed == 2 && (layout == Layout::of(1) || layout == MARKER)
}

fn converting(name: &str) -> String {
    format!("App {name} is converting its stored data to layout 2")
}

/// An App that restore leaves to its conversion.
pub(super) struct Waiting {
    name: String,
    created: u64,
    /// Keeps a stop waiting until the task has ended.
    tracked: watch::Receiver<()>,
}

/// The end of a conversion in the log.
fn finished(name: &str, report: &Report, took: Duration) -> String {
    let mut line = format!(
        "converted App {name}'s stored data to layout 2: {} objects and {} alarms in {:.1} s",
        report.objects,
        report.alarms,
        took.as_secs_f64()
    );
    if report.without_record > 0 {
        line.push_str(&format!(
            "; {} objects without a record left as they are",
            report.without_record
        ));
    }
    if report.entries_left_out > 0 {
        line.push_str(&format!(
            "; {} alarm entries left out",
            report.entries_left_out
        ));
    }
    line
}

/// The Apps whose Prefix a conversion's request may still change after
/// organismd stopped: a way back that began at once could finish, and the
/// request then land on what it left.
#[derive(Default)]
pub struct Unsettled(Mutex<BTreeSet<String>>);

impl Unsettled {
    pub fn any(&self) -> bool {
        !self.0.lock().unwrap().is_empty()
    }

    /// Runs `step`, which changes App `name`'s Prefix, and remembers the App
    /// until such a step returned `Ok`: one given up or failed may have left a
    /// request without an answer.
    async fn settle<T>(
        &self,
        name: &str,
        step: impl Future<Output = layout::Result<T>>,
    ) -> layout::Result<T> {
        self.0.lock().unwrap().insert(name.to_string());
        let done = step.await?;
        self.0.lock().unwrap().remove(name);
        Ok(done)
    }
}

fn retry(error: Error) -> layout::Error {
    layout::Error::Retry(anyhow!(error.message()))
}

impl Supervisor {
    /// Decides, as restore tracks `entry`, whether the App has to be
    /// converted before it can start. The caller holds the `apps` lock, which
    /// a stop takes too, so none misses the task.
    pub(super) fn awaits_conversion(&self, entry: &mut Entry) -> Option<Waiting> {
        if entry.deletion != Deletion::Live
            || !converts(entry.layout, crate::workerd::layout())
            || self.refuse_while_closing().is_err()
        {
            return None;
        }
        let name = entry.app.name.clone();
        // organismd starts no legacy record, converted or not.
        if !entry.is_workerd() {
            entry.held = Some(legacy_refusal(&name));
            return None;
        }
        entry.held = Some(converting(&name));
        Some(Waiting {
            name,
            created: entry.created,
            tracked: self.workerd_tasks.subscribe(),
        })
    }

    /// Converts and starts each App in `waiting`, in a task of its own.
    pub(super) fn convert_apps(self: &Arc<Self>, waiting: Vec<Waiting>) {
        let slots = Arc::new(Semaphore::new(AT_ONCE));
        for app in waiting {
            tokio::spawn(self.clone().convert_and_start(app, slots.clone()));
        }
    }

    async fn convert_and_start(self: Arc<Self>, app: Waiting, slots: Arc<Semaphore>) {
        let Waiting {
            name,
            created,
            tracked: _tracked,
        } = app;
        let mut backoff = Backoff::default();
        let record = loop {
            self.hold(&name, created, converting(&name));
            let Some(converted) = (self.until_stopped(self.convert(&name, created, &slots))).await
            else {
                return;
            };
            let (reason, again) = match converted {
                Ok(record) => break record,
                Err(layout::Error::Refused(reason)) => (reason, false),
                Err(error @ layout::Error::Retry(_)) => (
                    format!(
                        "App {name}'s stored data could not be converted to layout 2, which organismd tries again: {error}"
                    ),
                    true,
                ),
            };
            if self.cleanup_stop.is_cancelled() || self.bucket.fence().is_cancelled() {
                return;
            }
            eprintln!("organismd: {reason}");
            self.hold(&name, created, reason);
            if !again {
                return;
            }
            tokio::select! {
                () = self.cleanup_stop.cancelled() => return,
                () = self.bucket.fence().cancelled() => return,
                () = tokio::time::sleep(backoff.delay(Duration::ZERO)) => {}
            }
        };
        if record.copying.is_some() && !self.finish_interrupted_copy(&name, created).await {
            return;
        }
        if record.deployed.is_some() {
            self.restore_workerd(name.clone(), created).await;
        }
        let deleted = self.until_stopped(async {
            let credentials = self.storage.credentials();
            let bucket = credentials.prefix_bucket(&name, &self.bucket)?;
            if credentials.bucket(&name).is_some() && bucket.missing().await? {
                return Ok(0);
            }
            let deleting = layout::delete_old_alarms(&bucket, &name, &self.cleanup_stop);
            self.unsettled.settle(&name, deleting).await
        });
        if let Some(Err(error)) = deleted.await
            && !self.cleanup_stop.is_cancelled()
        {
            eprintln!(
                "organismd: could not delete App {name}'s alarm index of layout 1, which nothing reads any more: {error}"
            );
        }
    }

    /// Runs `work`, or gives it up once organismd has lost the lease, or has
    /// been stopping for [`STOP_GRACE`]. `work` itself starts no request
    /// after a stop.
    pub(super) async fn until_stopped<T>(&self, work: impl Future<Output = T>) -> Option<T> {
        tokio::select! {
            biased;
            () = self.bucket.fence().cancelled() => None,
            () = async {
                self.cleanup_stop.cancelled().await;
                tokio::time::sleep(STOP_GRACE).await;
            } => None,
            done = work => Some(done),
        }
    }

    /// One attempt, from the start: checks what is stored, records that the
    /// App is converting, converts it, and records layout 2. Holds the App's
    /// Roll lock, which only this task and the secrets sweep take while the
    /// layout refuses the App.
    async fn convert(&self, name: &str, created: u64, slots: &Semaphore) -> layout::Result<Record> {
        let stop = &self.cleanup_stop;
        let _slot = tokio::select! {
            biased;
            () = stop.cancelled() => return Err(stopping()),
            slot = slots.acquire() => slot.expect("the slots are never closed"),
        };
        let started = Instant::now();
        println!("organismd: converting App {name}'s stored data to layout 2");
        let lock = self.converted_entry(name, created, |entry| entry.roll_lock.clone())?;
        let _rolling = lock.lock().await;
        // Once settled, the record is the one tracked here, marker or not,
        // whatever became of an earlier attempt's writes.
        self.finish_repair(name).await.map_err(retry)?;
        let record = self.converted_entry(name, created, |entry| entry.record())?;
        let marked = record.layout == MARKER;
        let credentials = self.storage.credentials();
        let bucket = credentials.prefix_bucket(name, &self.bucket)?;
        // A bucket of the App's own is made at its first launch, so one that
        // never launched may have none, and nothing to convert.
        let never_launched = !marked
            && record.deployed.is_none()
            && credentials.bucket(name).is_some()
            && bucket.missing().await?;
        let (record, report) = if never_launched {
            (record, Report::default())
        } else {
            let plan = layout::inspect(&bucket, name, marked, stop).await?;
            let record = match marked {
                true => record,
                false => self.record_layout(record, MARKER).await?,
            };
            let converting = layout::convert(&bucket, name, plan, stop);
            let report = self.unsettled.settle(name, converting).await?;
            (record, report)
        };
        let record = self.record_layout(record, Layout::of(2)).await?;
        // Queued under the Roll lock, so ahead of any later Commit's entry.
        let deploys = self.converted_entry(name, created, |entry| entry.deploys.clone())?;
        self.check_deploys(&record, &deploys);
        println!("organismd: {}", finished(name, &report, started.elapsed()));
        Ok(record)
    }

    /// Writes `record` with `layout`, and only once the bucket acknowledged it
    /// takes it for the App's. A write that failed or got no answer is undone
    /// ([`Supervisor::write_record`]), at the latest by the next attempt.
    async fn record_layout(&self, record: Record, layout: Layout) -> layout::Result<Record> {
        if self.cleanup_stop.is_cancelled() {
            return Err(stopping());
        }
        let next = Record {
            layout,
            ..record.clone()
        };
        (self
            .write_record(&next, &Authority::default(), record)
            .await)
            .map_err(retry)?;
        self.converted_entry(&next.app.name, next.created, |entry| {
            entry.layout = layout;
            if entry.refusal().is_none() {
                entry.held = None;
            }
        })?;
        self.changed.notify_one();
        Ok(next)
    }

    /// Shows `reason` as the App's until its layout is served.
    fn hold(&self, name: &str, created: u64, reason: String) {
        let held = self.converted_entry(name, created, |entry| {
            let changed = entry.held.as_ref() != Some(&reason);
            entry.held = Some(reason);
            changed
        });
        if held.unwrap_or(false) {
            self.changed.notify_one();
        }
    }

    /// Runs `read` on the entry of the incarnation `created`. Nothing deletes
    /// or replaces an App whose layout is refused.
    fn converted_entry<T>(
        &self,
        name: &str,
        created: u64,
        read: impl FnOnce(&mut Entry) -> T,
    ) -> layout::Result<T> {
        let mut apps = self.apps.lock().unwrap();
        let entry = (apps.get_mut(name)).filter(|entry| entry.created == created);
        let entry = entry.ok_or_else(|| anyhow!("App {name} is gone"))?;
        Ok(read(entry))
    }
}

fn stopping() -> layout::Error {
    layout::Error::Retry(anyhow!("organismd is stopping"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::layout::Requests;

    #[test]
    fn only_layout_1_is_converted_and_only_to_layout_2() {
        let layout = |number, converting_to| Layout {
            number,
            converting_to,
        };
        assert!(converts(layout(1, None), 2));
        assert!(converts(layout(1, Some(2)), 2));
        for (stored, needed) in [
            (layout(1, None), 1),
            (layout(1, Some(2)), 1),
            (layout(1, Some(1)), 2),
            (layout(1, Some(3)), 2),
            (layout(2, None), 1),
            (layout(2, None), 2),
            (layout(2, Some(1)), 2),
            (layout(2, Some(2)), 2),
            (layout(3, None), 2),
            (layout(1, None), 3),
        ] {
            assert!(!converts(stored, needed), "{stored:?} to {needed}");
        }
    }

    #[tokio::test]
    async fn an_app_is_unsettled_until_a_step_of_it_succeeds() {
        let unsettled = Unsettled::default();
        let step = |result: layout::Result<()>| unsettled.settle("shop", async { result });
        step(Ok(())).await.unwrap();
        assert!(!unsettled.any());
        for error in [stopping(), layout::Error::Refused("changed".into())] {
            step(Err(error)).await.unwrap_err();
            assert!(unsettled.any());
            unsettled.settle("blog", async { Ok(()) }).await.unwrap();
            assert!(unsettled.any());
            step(Ok(())).await.unwrap();
            assert!(!unsettled.any());
        }
        let given_up = unsettled.settle("shop", std::future::pending::<layout::Result<()>>());
        let given_up = tokio::time::timeout(Duration::from_millis(1), given_up);
        assert!(given_up.await.is_err());
        assert!(unsettled.any());
    }

    #[test]
    fn the_last_line_names_what_was_left_only_when_there_is_any() {
        let mut report = Report {
            objects: 3,
            without_record: 0,
            alarms: 2,
            entries_left_out: 0,
            requests: Requests::default(),
        };
        let took = Duration::from_millis(1_250);
        let line = finished("shop", &report, took);
        assert!(line.ends_with("3 objects and 2 alarms in 1.2 s"), "{line}");
        report.without_record = 4;
        report.entries_left_out = 5;
        let line = finished("shop", &report, took);
        assert!(line.contains("4 objects without a record"), "{line}");
        assert!(line.contains("5 alarm entries left out"), "{line}");
    }
}
