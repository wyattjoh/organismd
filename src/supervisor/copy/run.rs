//! One copy of a class's objects, whichever way they go: the App stops, a
//! copier takes its place, and the App starts again. A task owns it, never the
//! request it answers.

use std::collections::BTreeMap;
use std::future::Future;
use std::sync::Arc;
use std::time::Duration;

use axum::http::{Method, StatusCode};
use bytes::Bytes;
use futures::FutureExt as _;
use http_body_util::BodyExt as _;
use hyper::body::Incoming;
use serde::Deserialize;
use serde_json::{Value, json};
use tokio::net::UnixStream;
use tokio::sync::{OwnedMutexGuard, mpsc, oneshot, watch};
use tokio::time::{Instant, timeout};

use super::super::operator::OperatorError;
use super::super::workerd_instance::{OWNERSHIP_LEASE, WorkerdInstance};
use super::super::{
    Entry, Error, Supervisor, busy, check_incarnation, live_in, not_found, present_in,
};
use super::admit::free_space;
use super::class::Class;
use super::launch::NotStarted;
use super::{CopyState, Phase, Progress, list};
use crate::access::{Scope, Validity, reach_app};
use crate::app_config::ClassId;
use crate::registry::{CopyOperation, Copying, Deployed, Record, Writing};
use crate::state::Authority;
use crate::token;

/// How many chunks wait for the client before the copier does.
const BODY_CHUNKS: usize = 4;
/// How often the client hears from a copy that has nothing else to send.
pub(super) const PROGRESS_INTERVAL: Duration = Duration::from_secs(5);
/// Why an App is held whose last Instance may still run. Its view and
/// organismd's log show it, so it quotes no error.
const UNCONFIRMED: &str = "the exit of its last Instance could not be confirmed";
/// How often an import's mark hears how many objects are whole.
const RECORD_INTERVAL: Duration = Duration::from_secs(10);
/// How long the client may take nothing of what waits for it.
const CLIENT_STALL: Duration = Duration::from_secs(60);
/// How long the copier may send nothing of what it was asked for.
pub(super) const COPIER_IDLE: Duration = Duration::from_secs(60);
/// workerd cuts an alarm handler off after 15 minutes, and with it the read of
/// its object. The copier holds every due alarm in its handler, so a fresh one
/// takes over before that.
const COPIER_MAX_AGE: Duration = Duration::from_secs(600);
/// How often an object is tried again that its last Instance may still hold.
const RETRY_INTERVAL: Duration = Duration::from_secs(1);
/// What stays free on the disk besides the room for the next object.
const SPARE_SPACE: u64 = 1 << 30;
/// How much of the disk has to be taken before the copier's files are worth its
/// restart.
const WORTH_SPACE: u64 = 64 << 20;
/// What workerd says of such an object.
const CONNECTION_LOST: &str = "Network connection lost";
/// The most an answer of the copier that isn't an object may have.
const MAX_ANSWER: usize = 64 << 10;
/// The most characters of a reason that go into a control line, which
/// [`Lines`] reads only if it is short.
const MAX_REASON: usize = 600;

/// [`COPIER_MAX_AGE`]. A debug build takes `ORGANISM_TEST_COPIER_MAX_AGE_MS`
/// instead, for tests that can't wait that long.
fn copier_max_age() -> Duration {
    let test = cfg!(debug_assertions)
        .then(|| std::env::var("ORGANISM_TEST_COPIER_MAX_AGE_MS").ok())
        .flatten();
    let test = test.and_then(|millis| millis.parse().ok());
    test.map_or(COPIER_MAX_AGE, Duration::from_millis)
}

/// Why a copy ends before it is whole.
pub(super) enum Ended {
    /// The App is being deleted, and isn't started again.
    Deleted,
    /// The next organismd starts the App.
    Stopping,
    /// The Bucket lease is lost, and with it the right to change anything.
    Fenced,
    Failed {
        /// The kind of failure, for organismd's log. What the copier says, and
        /// any other error's text, may name the App's keys and tables, which
        /// can be personal data or secrets: only the client is told that.
        logged: String,
        reason: String,
        /// What a request to the copier came to, if that is what failed.
        asked: Option<Asked>,
    },
}

/// What a request to the copier came to that it didn't grant.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum Asked {
    /// The copier found fault with it, as it would again, and did nothing.
    Refused,
    /// The copier may have done it all the same.
    Unanswered,
}

impl Ended {
    /// A failure in organismd's own words, which name no data of the App.
    pub(super) fn failed(reason: impl Into<String>) -> Self {
        let reason = reason.into();
        Self::told(reason.clone(), reason)
    }

    /// A failure whose `reason` only the client may read.
    pub(super) fn told(logged: impl Into<String>, reason: impl Into<String>) -> Self {
        Self::Failed {
            logged: logged.into(),
            reason: reason.into(),
            asked: None,
        }
    }

    /// The same failure, of a request to the copier that came to `came_to`.
    fn of(mut self, came_to: Asked) -> Self {
        if let Self::Failed { asked, .. } = &mut self {
            *asked = Some(came_to);
        }
        self
    }

    pub(super) fn asked(&self) -> Option<Asked> {
        match self {
            Self::Failed { asked, .. } => *asked,
            _ => None,
        }
    }

    /// What the client is told.
    pub(super) fn reason(&self) -> &str {
        match self {
            Self::Deleted => "the App is being deleted",
            Self::Stopping => "organismd is stopping",
            Self::Fenced => "organismd no longer holds the Bucket lease",
            Self::Failed { reason, .. } => reason,
        }
    }

    /// What organismd logs.
    pub(super) fn logged(&self) -> &str {
        match self {
            Self::Failed { logged, .. } => logged,
            _ => self.reason(),
        }
    }
}

impl From<anyhow::Error> for Ended {
    fn from(error: anyhow::Error) -> Self {
        Self::told("an internal error", format!("{error:#}"))
    }
}

impl From<Ended> for OperatorError {
    fn from(ended: Ended) -> Self {
        let reason = ended.reason().to_owned();
        match ended {
            Ended::Deleted | Ended::Failed { .. } => Error::Conflict(reason).into(),
            Ended::Stopping | Ended::Fenced => Self::Unavailable(reason),
        }
    }
}

/// Why the App isn't running after its copy.
enum Down {
    /// The import had begun to write, and not every object is whole.
    Held(String),
    NotStarted(String),
}

/// What ends a copy from outside.
#[derive(Clone)]
struct Watched {
    supervisor: Arc<Supervisor>,
    /// A DELETE waits until every receiver is gone.
    operators: watch::Receiver<bool>,
    stopping: watch::Receiver<bool>,
    validity: Validity,
    body: mpsc::Sender<Bytes>,
    /// Set once the import's first write is recorded. It is then completed
    /// without its client: neither what the client takes nor its token ends it.
    writing: bool,
}

impl Watched {
    async fn ended(mut self) -> Ended {
        tokio::select! {
            biased;
            () = self.supervisor.bucket.fence().cancelled() => Ended::Fenced,
            _ = self.operators.wait_for(|cancelled| *cancelled) => Ended::Deleted,
            _ = self.stopping.wait_for(|stopping| *stopping) => Ended::Stopping,
            () = self.supervisor.cleanup_stop.cancelled() => Ended::Stopping,
            id = self.validity.ended(), if !self.writing => {
                Ended::failed(format!("API token {id} was revoked or expired"))
            }
            () = self.body.closed(), if !self.writing => Ended::failed("the client went away"),
        }
    }
}

/// What a copy is admitted for.
pub(super) enum Admission {
    /// A copy of the class, of an App that serves.
    New(ClassId, CopyOperation),
    /// An import into the App's incarnation `created`, which may be held for an
    /// import that failed if that one had the same `plan`.
    Import {
        created: u64,
        class: ClassId,
        plan: String,
    },
    /// What may end the hold of an App whose import failed. The mark stays as
    /// it is, in the record too, until the objects are whole.
    Held,
}

/// An admitted copy, which refuses every other change of its App.
pub(super) struct Copy {
    pub name: String,
    created: u64,
    operation: CopyOperation,
    /// The mark's ID, which a half-written object carries too.
    pub id: String,
    /// The class the mark names.
    pub class: ClassId,
    /// Why the import before this copy failed, of an App held for it. It goes
    /// back to that hold unless the objects are whole at the end.
    hold: Option<String>,
    /// How many objects, in the order of the file, an earlier run of the same
    /// import left whole, if it had begun to write.
    pub repeats: Option<u64>,
    record: Record,
    deployed: Deployed,
    watched: Watched,
    /// When the client was last sent a control line.
    pub told: Instant,
    /// Whether what the client was sent ends within a line.
    mid_line: bool,
    pub progress: Progress,
    /// What the client is told of a complete copy, before the last line.
    pub outcome: Option<Value>,
    /// When the mark last said how many objects are written.
    recorded: Instant,
    /// The App's last Instance, and then each copier after the other.
    last: Option<Arc<WorkerdInstance>>,
    /// How many bytes the disk had left when that one started, its files empty.
    free: u64,
    /// The Ceiling that a copier gets, if anything enforces one.
    ceiling_mb: Option<u64>,
    /// Set once the last Instance can't be told to be gone.
    unconfirmed: bool,
    _roll: OwnedMutexGuard<()>,
    /// Keeps a stop waiting until the mark is settled.
    tracked: watch::Receiver<()>,
}

/// App `name`, if an import that failed left it held and no Instance that
/// copies can run.
fn held_in<'a>(apps: &'a BTreeMap<String, Entry>, name: &str) -> Result<&'a Entry, Error> {
    let entry = present_in(apps, name)?;
    let Some(copy) = &entry.copying else {
        let why = format!("App {name} has no failed import to discard");
        return Err(Error::Conflict(why));
    };
    if copy.refusal(name).is_some() {
        return Ok(entry);
    }
    Err((copy.held.clone()).map_or_else(|| busy(name), Error::Conflict))
}

impl Supervisor {
    /// Admits a copy of App `name`. The Worker of a class named for a new one
    /// is known only once [`Copy::start`] has read the Artifacts. What the copy
    /// sends the client is what the receiver gets.
    pub(super) fn admit_copy(
        self: &Arc<Self>,
        name: &str,
        admission: Admission,
        scope: Option<&Scope>,
        validity: Validity,
        stopping: watch::Receiver<bool>,
    ) -> Result<(Copy, mpsc::Receiver<Bytes>), OperatorError> {
        let (body, sent) = mpsc::channel(BODY_CHUNKS);
        let id = token::hex(&token::random::<16>().map_err(Error::Internal)?);
        let new = |class, operation| Copying {
            id,
            class,
            operation,
            writing: None,
        };
        let copy = {
            let mut apps = self.apps.lock().unwrap();
            // Check Scope before disclosing the App's state.
            let entry = apps.get(name).ok_or_else(|| not_found(name))?;
            reach_app(scope, name, entry.managed_by.as_ref())?;
            let mut repeats = None;
            let (entry, mark) = match admission {
                Admission::New(class, operation) => {
                    (live_in(&apps, name)?, Some(new(class, operation)))
                }
                Admission::Import {
                    created,
                    class,
                    plan,
                } => {
                    check_incarnation(name, created, entry.created)?;
                    repeats = (entry.copying.as_ref())
                        .and_then(|copy| copy.failed())
                        .filter(|(_, writing)| writing.plan == plan)
                        .map(|(_, writing)| writing.done);
                    match repeats {
                        // What is half written carries the ID of its mark.
                        Some(_) => (held_in(&apps, name)?, None),
                        None => {
                            let mark = new(class, CopyOperation::Import);
                            (live_in(&apps, name)?, Some(mark))
                        }
                    }
                }
                Admission::Held => (held_in(&apps, name)?, None),
            };
            if *stopping.borrow() || self.refuse_while_closing().is_err() {
                return Err(Ended::Stopping.into());
            }
            let hold = entry.copying.as_ref().and_then(|copy| copy.failed.clone());
            let mark = (mark.or_else(|| entry.record().copying)).ok_or_else(|| busy(name))?;
            let deployed = entry.deployed.clone().filter(|_| entry.is_workerd());
            let deployed = deployed.ok_or_else(|| {
                let objects = match mark.operation {
                    CopyOperation::Export => "whose objects to export",
                    CopyOperation::Import => "to import objects for",
                };
                Error::Conflict(format!("App {name} has no Commit {objects}"))
            })?;
            let last = (entry.copying.as_ref()).and_then(|copy| copy.last.clone());
            let roll = (entry.roll_lock.clone().try_lock_owned()).map_err(|_| busy(name))?;
            let copy = Copy {
                name: name.to_owned(),
                created: entry.created,
                operation: mark.operation,
                id: mark.id.clone(),
                class: mark.class.clone(),
                hold,
                repeats,
                record: entry.record(),
                deployed,
                watched: Watched {
                    supervisor: self.clone(),
                    operators: entry.operators.subscribe(),
                    stopping,
                    validity,
                    body,
                    writing: false,
                },
                told: Instant::now(),
                mid_line: false,
                progress: Progress::default(),
                outcome: None,
                recorded: Instant::now(),
                last: last.clone().or_else(|| entry.workerd.clone()),
                free: 0,
                ceiling_mb: self.enforced_ceiling(&apps, entry)?,
                unconfirmed: false,
                _roll: roll,
                tracked: self.workerd_tasks.subscribe(),
            };
            let entry = apps.get_mut(name).expect("live");
            entry.copying = Some(CopyState {
                mark,
                progress: Some(Progress::default()),
                held: None,
                failed: None,
                last,
            });
            copy
        };
        self.changed.notify_one();
        Ok((copy, sent))
    }
}

/// What a copy does with the objects.
pub(super) trait Work: Send + 'static {
    /// What organismd's log calls it.
    const NAME: &str;

    /// Refuses `class` of App `app` and its Ceiling, as they now are, while the
    /// App still serves.
    fn admit(&mut self, _app: &str, _class: &Class, _ceiling_mb: Option<u64>) -> Result<(), Error> {
        Ok(())
    }

    /// Starts by stopping the App ([`Copy::open`]), and sends the client
    /// everything but the last control line.
    fn run(
        &mut self,
        copy: &mut Copy,
        class: &Class,
    ) -> impl Future<Output = Result<(), Ended>> + Send;
}

impl Copy {
    /// Does `work` in a task of its own. Everything that can be refused while
    /// the App still serves is an error.
    pub(super) async fn start<W: Work>(
        self,
        class: &str,
        worker: Option<&str>,
        work: W,
    ) -> Result<(), OperatorError> {
        let (admit, admitted) = oneshot::channel();
        let failed = format!("the {} failed", W::NAME);
        let (class, worker) = (class.to_owned(), worker.map(str::to_owned));
        tokio::spawn(self.run(class, worker, admit, work));
        // Nothing but a panic drops the sender.
        admitted
            .await
            .unwrap_or_else(|_| Err(Ended::failed(failed).into()))
    }

    async fn run<W: Work>(
        mut self,
        class: String,
        worker: Option<String>,
        admit: oneshot::Sender<Result<(), OperatorError>>,
        mut work: W,
    ) {
        let class = match self.mark(&class, worker.as_deref(), &mut work).await {
            Ok(class) => class,
            Err(refused) => {
                self.withdraw();
                let _ = admit.send(Err(refused));
                return;
            }
        };
        // When the client has gone, so has the body, which ends the copy.
        let _ = admit.send(Ok(()));
        let shown = format!(
            "the {} of {} of App {}",
            W::NAME,
            class.id.class_name,
            self.name
        );
        println!("organismd: {shown} started");
        let stopped = self.watched.clone().ended().now_or_never();
        let (ended, stopped) = match stopped {
            Some(ended) => (Some(ended), false),
            None => (work.run(&mut self, &class).await.err(), true),
        };
        let mut owed = Vec::new();
        if let Some(ended) = &ended {
            eprintln!("organismd: {shown} failed: {}", ended.logged());
            owed = self
                .report(json!({ "control": "error", "message": cut(ended.reason()) }))
                .await;
        } else {
            println!("organismd: {shown} is whole; starting the App again");
            if let Some(outcome) = self.outcome.take() {
                owed.extend_from_slice(&control(&outcome));
            }
        }
        let (body, tracked) = (self.watched.body.clone(), self.tracked.clone());
        let started = self.finish(ended, stopped).await;
        // A stop needn't wait for the client.
        drop(tracked);
        let done = match started {
            Ok(()) => json!({ "control": "done", "started": true }),
            Err(Down::NotStarted(why)) => {
                json!({ "control": "done", "started": false, "startError": cut(&why) })
            }
            Err(Down::Held(why)) => {
                json!({ "control": "done", "started": false, "held": cut(&why) })
            }
        };
        owed.extend_from_slice(&control(&done));
        hand_over(&body, owed).await;
    }

    pub(super) fn supervisor(&self) -> Arc<Supervisor> {
        self.watched.supervisor.clone()
    }

    /// Finds the class and records the mark, while the App still serves.
    async fn mark(
        &mut self,
        class: &str,
        worker: Option<&str>,
        work: &mut impl Work,
    ) -> Result<Class, OperatorError> {
        let supervisor = self.supervisor();
        let found = supervisor.class_to_copy(&self.record, &self.deployed, class, worker);
        let class = tokio::select! {
            biased;
            ended = self.watched.clone().ended() => return Err(ended.into()),
            found = found => found?,
        };
        work.admit(&self.name, &class, self.ceiling_mb)?;
        if self.hold.is_some() {
            return Ok(class);
        }
        self.class = class.id.clone();
        supervisor.copied_entry(&self.name, self.created, |entry| {
            if let Some(copy) = &mut entry.copying {
                copy.mark.class = class.id.clone();
            }
        })?;
        let authority = Authority::new(None, self.watched.validity.clone());
        (supervisor.write_copy_mark(&self.name, self.created, &authority)).await?;
        Ok(class)
    }

    /// Ends a copy that the App wasn't stopped for, or that found it held.
    fn withdraw(self) {
        let supervisor = self.supervisor();
        if let Some(why) = &self.hold {
            let _ = supervisor.fail_copy(&self.name, self.created, why);
            return;
        }
        let _ = supervisor.copied_entry(&self.name, self.created, |entry| entry.copying = None);
        supervisor.changed.notify_one();
        self.resume();
    }

    /// Lets go of the App, and starts it again if it isn't running: a crash
    /// restart that came due during the copy has given up. Does nothing for an
    /// App that a DELETE takes.
    fn resume(self) {
        let supervisor = self.supervisor();
        let (name, created) = (self.name.clone(), self.created);
        let running = (self.last.as_ref()).is_some_and(|instance| instance.running());
        if !running && let Some(last) = &self.last {
            // Ends the loop that would restart it, should that still wait.
            last.retired.cancel();
        }
        drop(self);
        if !running {
            supervisor.supervise_workerd(name, created, None);
        }
    }

    /// Stops the App, starts a copier, and returns what [`list::objects`] found.
    pub(super) async fn open(&mut self, class: &Class) -> Result<BTreeMap<String, u64>, Ended> {
        self.enter(Phase::Stopping);
        if let Some(instance) = self.last.clone() {
            instance.retired.cancel();
            self.retire(&instance).await?;
        }
        self.enter(Phase::Opening);
        let supervisor = self.supervisor();
        let credentials = supervisor.storage.credentials();
        let bucket = credentials.prefix_bucket(&self.name, &supervisor.bucket)?;
        let name = self.name.clone();
        let listed = self.until(list::objects(&bucket, &name, &class.unique_key));
        let ids = listed
            .await?
            .map_err(|error| Ended::told("its objects can't be listed", format!("{error:#}")))?;
        self.launch(class).await?;
        Ok(ids)
    }

    /// Records that the import writes from here on, as `writing` says. Until
    /// this returned `Ok` nothing may be written, and whatever ends the import
    /// leaves the App as it was. From then on the client no longer matters,
    /// and only a complete import, a repeat or a discard lets the App start.
    /// The client is told first, so that it never says that nothing was
    /// written once something may be.
    pub(super) async fn begin_writing(&mut self, writing: Writing) -> Result<(), Ended> {
        let told = Progress {
            phase: Phase::Writing,
            objects: writing.objects,
            objects_done: writing.done,
            ..self.progress.clone()
        };
        self.send(progress_line(&told)).await?;
        let supervisor = self.supervisor();
        let (name, created) = (self.name.clone(), self.created);
        let authority = Authority::new(None, self.watched.validity.clone());
        let recorded = supervisor.record_writing(&name, created, writing, &authority);
        if let Err(error) = self.waiting(recorded).await {
            let logged = "could not record that the import begins to write";
            let reason = format!("{logged}: {}", error.message());
            return Err(Ended::told(logged, reason));
        }
        // The record may have taken long, and nothing is written yet.
        if let Some(ended) = self.watched.clone().ended().now_or_never() {
            self.unrecord_writing().await;
            return Err(ended);
        }
        self.recorded = Instant::now();
        self.watched.writing = true;
        // From here on, why this import ends is what counts.
        self.hold = None;
        self.progress.objects = told.objects;
        self.progress.objects_done = told.objects_done;
        self.enter(Phase::Writing);
        Ok(())
    }

    /// Takes back that the import writes, before it wrote anything. The mark of
    /// a repeat stays, as the import before it did write.
    async fn unrecord_writing(&mut self) {
        if self.hold.is_some() {
            return;
        }
        let supervisor = self.supervisor();
        let (name, created) = (self.name.clone(), self.created);
        let _ = supervisor.copied_entry(&name, created, |entry| {
            if let Some(copy) = &mut entry.copying {
                copy.mark.writing = None;
            }
        });
        // Now, as the mark is cleared only once the copier has stopped.
        let recorded = self.waiting(supervisor.record_written(&name, created));
        if let Err(error) = recorded.await {
            eprintln!(
                "organismd: could not record that the import of App {name} wrote nothing: {}",
                error.message()
            );
        }
    }

    /// Goes on to empty `objects` objects for a discard, which from here on
    /// needs neither the client nor its token. The mark already says that not
    /// every object is whole.
    pub(super) fn begin_emptying(&mut self, objects: u64) -> Result<(), Ended> {
        if let Some(ended) = self.watched.clone().ended().now_or_never() {
            return Err(ended);
        }
        self.watched.writing = true;
        self.progress.objects = objects;
        self.progress.objects_done = 0;
        self.enter(Phase::Emptying);
        Ok(())
    }

    /// Counts one more object of the import that is whole.
    pub(super) async fn wrote_object(&mut self) {
        self.progress.objects_done += 1;
        self.show();
        let supervisor = self.supervisor();
        let _ = supervisor.count_written(&self.name, self.created, self.progress.objects_done);
        if self.recorded.elapsed() >= RECORD_INTERVAL {
            self.record_written().await;
        }
    }

    /// Records how many objects are whole. The import doesn't depend on it: a
    /// repeat writes those again that the mark doesn't count.
    async fn record_written(&mut self) {
        let supervisor = self.supervisor();
        let (name, created) = (self.name.clone(), self.created);
        let recorded = self.waiting(supervisor.record_written(&name, created));
        if let Err(error) = recorded.await {
            eprintln!(
                "organismd: could not record how far the import of App {name} is: {}",
                error.message()
            );
        }
        self.recorded = Instant::now();
    }

    /// Ends the mark and starts the App again, whatever became of the copy,
    /// unless the Instance before can't be told to be gone, or an import had
    /// begun to write and isn't complete: then the App is held.
    async fn finish(mut self, ended: Option<Ended>, stopped: bool) -> Result<(), Down> {
        let supervisor = self.supervisor();
        let (name, created) = (self.name.clone(), self.created);
        let unfinished = supervisor.copied_entry(&name, created, |entry| {
            let mark = &mut entry.copying.as_mut()?.mark;
            if ended.is_none() {
                // Complete, should anything below leave the mark to
                // [`Supervisor::finish_interrupted_copy`].
                mark.writing = None;
            }
            mark.unfinished().cloned()
        });
        let held = matches!(unfinished, Ok(Some(_)));
        let down = match held {
            true => Down::Held,
            false => Down::NotStarted,
        };
        if matches!(ended, Some(Ended::Fenced)) || supervisor.bucket.fence().is_cancelled() {
            // The next organismd finds the mark.
            return Err(down(Ended::Fenced.reason().to_owned()));
        }
        self.enter(Phase::Finishing);
        if ended.is_none() && self.watched.writing {
            // Stopping the copier takes a while. An organismd that starts
            // meanwhile still waits for its leases, as the mark stays.
            self.record_written().await;
        }
        if stopped
            && let Some(last) = self.last.clone()
            && self.waiting(last.finish_handoff()).await.is_err()
        {
            self.unconfirmed = true;
        }
        let hold = self.hold.take();
        let failed = (ended.as_ref())
            .filter(|_| held)
            .map(|ended| match (hold, ended) {
                (Some(before), _) => before,
                // Seen only when that DELETE fails.
                (None, Ended::Deleted) => "a DELETE ended it".to_owned(),
                (None, _) => ended.logged().to_owned(),
            });
        if let Some(why) = &failed {
            let _ = supervisor.fail_copy(&name, created, why);
            let _ = supervisor.copied_entry(&name, created, |entry| {
                if let Some(copy) = &mut entry.copying {
                    copy.last = self.last.clone();
                }
            });
        }
        if stopped && self.unconfirmed {
            if self.watched.writing {
                let _ = supervisor.hold_copy(&name, created, UNCONFIRMED);
                // For an organismd that starts before the leases have ended.
                self.record_written().await;
            }
            return Err(down(self.hold()));
        }
        if stopped && self.operation == CopyOperation::Import {
            self.waiting(supervisor.delete_rehearsal(&name)).await;
        }
        if let Some(why) = failed {
            if *self.watched.operators.borrow() {
                return Err(Down::NotStarted(Ended::Deleted.reason().to_owned()));
            }
            self.record_written().await;
            return Err(Down::Held(why));
        }
        let cleared = self.waiting(supervisor.clear_copy_mark(&name, created));
        if let Err(error) = cleared.await {
            eprintln!(
                "organismd: could not clear the copy mark of App {name}, which its next start tries again: {}",
                error.message()
            );
        }
        // A DELETE or a stop may also have come after the copy ended.
        let ended = match &ended {
            Some(ended @ (Ended::Deleted | Ended::Stopping)) => Some(ended.reason().to_owned()),
            _ if *self.watched.operators.borrow() => Some(Ended::Deleted.reason().to_owned()),
            _ if *self.watched.stopping.borrow() => Some(Ended::Stopping.reason().to_owned()),
            _ => None,
        };
        if let Some(why) = ended {
            // It starts nothing once organismd is stopping or the App is gone.
            if !*self.watched.stopping.borrow() {
                self.resume();
            }
            return Err(Down::NotStarted(why));
        }
        if !stopped {
            let running = (self.last.as_ref()).is_some_and(|instance| instance.running());
            self.resume();
            return match running {
                true => Ok(()),
                false => Err(Down::NotStarted("the App was not running".to_owned())),
            };
        }
        let last = self.last.clone();
        let start = supervisor.start_committed_workerd(&name, created, 0, last.as_deref());
        let started = self.waiting(start).await;
        // Before the App is supervised, which takes the Roll lock to restart it.
        drop(self);
        let result = match &started {
            Ok(_) => Ok(()),
            Err(error) => {
                let why = error.message();
                eprintln!("organismd: could not start App {name} after its copy: {why}");
                let _ = supervisor.live_entry(&name, |entry| {
                    if entry.created == created {
                        entry.start_error = Some(why.clone());
                    }
                });
                supervisor.changed.notify_one();
                Err(Down::NotStarted(why))
            }
        };
        supervisor.supervise_workerd(name, created, started.ok());
        result
    }

    /// Leaves the App stopped and marked until no Instance holds a lease in
    /// its Prefix, as an organismd does that finds the mark of an earlier one.
    fn hold(self) -> String {
        let supervisor = self.supervisor();
        let (name, created) = (self.name.clone(), self.created);
        let _ = supervisor.hold_copy(&name, created, UNCONFIRMED);
        let tracked = self.tracked.clone();
        // A DELETE that waited is refused now.
        drop(self);
        let held = UNCONFIRMED.to_owned();
        tokio::spawn(async move {
            let _tracked = tracked;
            if supervisor.finish_interrupted_copy(&name, created).await {
                supervisor.restore_workerd(name, created).await;
            }
        });
        held
    }

    /// Stops `instance`, and waits out the leases it died holding.
    async fn retire(&mut self, instance: &Arc<WorkerdInstance>) -> Result<(), Ended> {
        let stopping = instance.clone();
        let lapse = self
            .waiting(async move { stopping.finish_handoff().await })
            .await
            .map_err(|error| {
                self.unconfirmed = true;
                let logged = "an Instance could not be confirmed stopped";
                Ended::told(logged, format!("{logged}: {error:#}"))
            })?;
        match lapse {
            Some(lapse) => self.until(tokio::time::sleep_until(lapse.into())).await,
            None => Ok(()),
        }
    }

    /// Starts a copier, once the Instance before is known to be gone.
    async fn launch(&mut self, class: &Class) -> Result<(), Ended> {
        let supervisor = self.supervisor();
        let (record, deployed) = (self.record.clone(), self.deployed.clone());
        let (last, tracked) = (self.last.clone(), self.tracked.clone());
        let writes = self.operation == CopyOperation::Import;
        // To completion, so that no launch is left half done.
        let launched =
            supervisor.launch_copier(&record, &deployed, class, last.as_deref(), writes, tracked);
        let why = match self.waiting(launched).await {
            Ok(copier) => {
                self.last = Some(copier);
                self.free = free_space(&supervisor.data_dir).unwrap_or(0);
                return Ok(());
            }
            Err(NotStarted::Failed(error)) => error.message(),
            Err(NotStarted::Unconfirmed(error)) => {
                self.unconfirmed = true;
                format!("{error:#}")
            }
        };
        let logged = "the Instance that copies could not start";
        Err(Ended::told(logged, format!("{logged}: {why}")))
    }

    pub(super) fn copier(&self) -> Arc<WorkerdInstance> {
        self.last.clone().expect("the copier was started")
    }

    /// Replaces a copier that has grown old, and returns whether it did. Call
    /// it between two objects, or between two requests that write one.
    pub(super) async fn refresh(&mut self, class: &Class) -> Result<bool, Ended> {
        if self.copier().uptime() < copier_max_age() {
            return Ok(false);
        }
        println!(
            "organismd: replacing the copier of App {} before object {} ({:?})",
            self.name,
            self.progress.objects_done + 1,
            self.progress.phase
        );
        self.replace(class).await?;
        Ok(true)
    }

    /// Starts another copier in the place of this one, whatever became of it.
    /// Once it returns, nothing that the last one was asked for can be done any
    /// more, and the files it kept of the objects it wrote are gone.
    pub(super) async fn replace(&mut self, class: &Class) -> Result<(), Ended> {
        let copier = self.copier();
        self.retire(&copier).await?;
        self.launch(class).await
    }

    /// Makes room on the disk for an object of `bytes`, if there is little and
    /// the copier's files take some of it: those of every object it opened. Call
    /// it between two objects, before each that is opened.
    pub(super) async fn make_room(&mut self, class: &Class, bytes: u64) -> Result<(), Ended> {
        let free = free_space(&self.supervisor().data_dir)
            .map_err(|error| Ended::failed(format!("can't tell how full the disk is: {error}")))?;
        if !is_tight(free, bytes, self.free) {
            return Ok(());
        }
        println!(
            "organismd: replacing the copier of App {}, whose files fill the disk",
            self.name
        );
        self.replace(class).await
    }

    /// Counts `bytes` that the copier wrote.
    pub(super) fn wrote(&mut self, bytes: u64) {
        self.progress.bytes += bytes;
        self.show();
    }

    /// Asks the copier to `operation` the object with `body`, again while its
    /// last Instance may still hold it, unless that could `write` twice. A
    /// refusal is an error, and so is no answer for `idle`.
    pub(super) async fn ask(
        &mut self,
        operation: &str,
        id: &str,
        body: Bytes,
        idle: Duration,
    ) -> Result<(StatusCode, Incoming), Ended> {
        let lapse = Instant::now() + OWNERSHIP_LEASE;
        loop {
            let copier = self.copier();
            let uri = match operation {
                // Tried in an object of its own.
                "rehearse" => "/rehearse".to_owned(),
                _ => format!("/{operation}/{id}"),
            };
            let body = body.clone();
            let asked = async {
                let request = axum::http::Request::builder()
                    .method(Method::POST)
                    .uri(uri)
                    .header(hyper::header::HOST, "operator")
                    .body(axum::body::Body::from(body))?;
                let socket = UnixStream::connect(&copier.operator_path).await?;
                crate::http::send_request(socket, request).await
            };
            let asked = self.until(timeout(idle, asked)).await?;
            let response = match asked {
                Ok(Ok(response)) => response,
                Ok(Err(_)) => return Err(gone(&copier, id).await),
                Err(_) => return Err(silent(id, idle)),
            };
            let (status, body) = (response.status(), response.into_body());
            if status.is_success() {
                return Ok((status, body));
            }
            #[derive(Deserialize)]
            struct Refused {
                error: String,
            }
            let answer = self.until(answer(id, body)).await??;
            let why = match serde_json::from_slice::<Refused>(&answer) {
                Ok(Refused { error }) => error,
                Err(_) => format!("object {id}: the copier answered {status}"),
            };
            if status != StatusCode::SERVICE_UNAVAILABLE
                || !why.contains(CONNECTION_LOST)
                || operation == "write"
                || Instant::now() >= lapse
            {
                let asked = match status {
                    StatusCode::UNPROCESSABLE_ENTITY => Asked::Refused,
                    _ => Asked::Unanswered,
                };
                return Err(refused(operation, id, &why).of(asked));
            }
            self.until(tokio::time::sleep(RETRY_INTERVAL)).await?;
        }
    }

    /// Waits for `work`, or until the copy has to end, telling the client
    /// meanwhile that it is still under way.
    pub(super) async fn until<T>(&mut self, work: impl Future<Output = T>) -> Result<T, Ended> {
        let ended = self.watched.clone().ended();
        tokio::pin!(ended, work);
        loop {
            let due = self.told + PROGRESS_INTERVAL;
            tokio::select! {
                biased;
                ended = &mut ended => return Err(ended),
                done = &mut work => return Ok(done),
                () = tokio::time::sleep_until(due) => self.tick(),
            }
        }
    }

    /// [`Copy::until`], for what must not be given up half-way.
    async fn waiting<T>(&mut self, work: impl Future<Output = T>) -> T {
        tokio::pin!(work);
        loop {
            let due = self.told + PROGRESS_INTERVAL;
            tokio::select! {
                biased;
                done = &mut work => return done,
                () = tokio::time::sleep_until(due) => self.tick(),
            }
        }
    }

    fn tick(&mut self) {
        let line = self.tell();
        // A full channel already keeps the client busy.
        if !self.mid_line {
            let _ = self.watched.body.try_send(line);
        }
    }

    /// The next progress line.
    pub(super) fn tell(&mut self) -> Bytes {
        self.told = Instant::now();
        self.show();
        self.supervisor().changed.notify_one();
        progress_line(&self.progress)
    }

    /// Starts `phase`, which the client and the App's view are told.
    pub(super) fn enter(&mut self, phase: Phase) {
        self.progress.phase = phase;
        self.tick();
    }

    /// Puts the progress in the App's view.
    pub(super) fn show(&self) {
        let _ = (self.watched.supervisor).copied_entry(&self.name, self.created, |entry| {
            if let Some(copy) = &mut entry.copying {
                copy.progress = Some(self.progress.clone());
            }
        });
    }

    /// Hands `bytes`, which are whole lines of the import or any part of the
    /// export's file, to the client. Once an import writes, the client gets
    /// them only if that takes no time.
    pub(super) async fn send(&mut self, bytes: Bytes) -> Result<(), Ended> {
        let Some(&last) = bytes.last() else {
            return Ok(());
        };
        let body = &self.watched.body;
        if self.watched.writing {
            if !self.mid_line {
                let _ = body.try_send(bytes);
            }
            return Ok(());
        }
        tokio::select! {
            biased;
            ended = self.watched.clone().ended() => return Err(ended),
            sent = timeout(CLIENT_STALL, body.send(bytes)) => match sent {
                Ok(Ok(())) => {}
                Ok(Err(_)) => return Err(Ended::failed("the client went away")),
                Err(_) => return Err(Ended::failed(format!(
                    "the client took nothing for {}s",
                    CLIENT_STALL.as_secs()
                ))),
            }
        }
        self.mid_line = last != b'\n';
        Ok(())
    }

    /// Sends a control line whatever ended the copy, after the rest of a line
    /// that was cut: nobody keeps that file. Returns what the client didn't
    /// take in time, which has to come before anything else.
    async fn report(&mut self, line: Value) -> Vec<u8> {
        let mut bytes = Vec::new();
        if self.mid_line {
            bytes.push(b'\n');
        }
        bytes.extend_from_slice(&control(&line));
        // The App waits for this.
        let patience = match self.watched.writing {
            true => Duration::ZERO,
            false => PROGRESS_INTERVAL,
        };
        let sent = self.watched.body.send(bytes.clone().into());
        match timeout(patience, sent).await {
            Ok(_) => {
                self.mid_line = false;
                Vec::new()
            }
            Err(_) => {
                // Nothing may follow until that is sent.
                self.mid_line = true;
                bytes
            }
        }
    }
}

/// Whether `free` bytes may not do for an object of `bytes`, while so much was
/// taken since there were `before` that it is worth the copier's restart.
fn is_tight(free: u64, bytes: u64, before: u64) -> bool {
    free < SPARE_SPACE.saturating_add(bytes.saturating_mul(2))
        && before.saturating_sub(free) >= WORTH_SPACE
}

/// Gives the client the last lines. The App no longer waits for it, so a slow
/// one gets them too.
async fn hand_over(body: &mpsc::Sender<Bytes>, lines: Vec<u8>) {
    let _ = timeout(CLIENT_STALL, body.send(lines.into())).await;
}

fn progress_line(progress: &Progress) -> Bytes {
    let mut line = json!({ "control": "progress" });
    let progress = serde_json::to_value(progress).expect("numbers and a name");
    for (key, value) in progress.as_object().expect("a map") {
        line[key] = value.clone();
    }
    control(&line)
}

pub(super) fn control(line: &Value) -> Bytes {
    // `serde_json` sorts the keys, and the first bytes say what the line is.
    let Value::Object(mut fields) = line.clone() else {
        unreachable!("a control line is a map");
    };
    let kind = fields.remove("control").expect("its kind");
    let mut text = format!("{{\"control\":{kind}");
    for (key, value) in fields {
        text.push_str(&format!(",{}:{value}", Value::String(key)));
    }
    text.push_str("}\n");
    text.into()
}

fn cut(text: &str) -> String {
    text.chars().take(MAX_REASON).collect()
}

/// A whole answer of the copier about object `id` that is no object.
pub(super) async fn answer(id: &str, body: Incoming) -> Result<Bytes, Ended> {
    let body = http_body_util::Limited::new(body, MAX_ANSWER);
    let body = timeout(COPIER_IDLE, body.collect())
        .await
        .map_err(|_| silent(id, COPIER_IDLE))?;
    let body = body.map_err(|error| {
        malformed(id, &format!("no whole answer: {error}")).of(Asked::Unanswered)
    })?;
    Ok(body.to_bytes())
}

/// The copier could not `operation` object `id`, for the reason `why` it gave.
pub(super) fn refused(operation: &str, id: &str, why: &str) -> Ended {
    Ended::told(
        format!("object {id}: the copier could not {operation} it"),
        why,
    )
}

/// The copier sent `what`, which may quote it, about object `id`.
pub(super) fn malformed(id: &str, what: &str) -> Ended {
    Ended::told(
        format!("object {id}: what the copier sent can't be read"),
        format!("object {id}: the copier sent {what}"),
    )
}

/// Why a copy ends whose copier sent nothing of object `id` for `idle`.
pub(super) fn silent(id: &str, idle: Duration) -> Ended {
    Ended::failed(format!(
        "object {id}: the Instance that copies sent nothing for {}s",
        idle.as_secs()
    ))
    .of(Asked::Unanswered)
}

/// Why the copier broke a connection off.
pub(super) async fn gone(copier: &WorkerdInstance, id: &str) -> Ended {
    // Its exit shows a moment after its sockets close.
    let _ = timeout(Duration::from_secs(1), copier.exited()).await;
    let view = copier.view("", 0);
    let why = match (view.running, view.exit_reason, view.error) {
        (true, ..) => "broke the connection off".to_owned(),
        (_, Some(reason), _) => format!("exited (reason: {reason})"),
        (_, None, Some(error)) => error,
        (_, None, None) => "exited".to_owned(),
    };
    // An exit's error can end with what the copier printed.
    Ended::told(
        format!("object {id}: the Instance that copies broke off"),
        format!("object {id}: the Instance that copies: {why}"),
    )
    .of(Asked::Unanswered)
}

#[cfg(test)]
mod tests {
    use super::super::tests::{Shared, copied, copying, stored, writing};
    use super::*;
    use crate::objects::{self, Kind, Lines, Piece};
    use crate::registry::Layout;

    const SOON: Duration = Duration::from_millis(50);

    struct Admitted {
        supervisor: Arc<Supervisor>,
        store: Shared,
        copy: Copy,
        client: mpsc::Receiver<Bytes>,
        revoked: tokio_util::sync::CancellationToken,
        stopping: watch::Sender<bool>,
    }

    /// An import of App shop whose mark is recorded.
    async fn admitted() -> Admitted {
        let (supervisor, store) = copied().await;
        let supervisor = Arc::new(supervisor);
        let committed = |entry: &mut super::super::Entry| {
            entry.copying = None;
            entry.layout = Layout::of(crate::workerd::layout());
            entry.deployed = serde_json::from_value(json!({ "workers": [] })).unwrap();
        };
        assert!(supervisor.copied_entry("shop", 1, committed).is_ok());
        let (validity, revoked) = Validity::revocable("t");
        let stopping = watch::Sender::new(false);
        let admitted = supervisor.admit_copy(
            "shop",
            Admission::New(ClassId::new("shop", "Room"), CopyOperation::Import),
            None,
            validity,
            stopping.subscribe(),
        );
        let (copy, client) = admitted.unwrap_or_else(|_| panic!("refused"));
        let authority = Authority::default();
        let marked = supervisor.write_copy_mark("shop", 1, &authority);
        assert!(marked.await.is_ok());
        Admitted {
            supervisor,
            store,
            copy,
            client,
            revoked,
            stopping,
        }
    }

    fn reason<T>(result: Result<T, Ended>) -> String {
        match result {
            Ok(_) => panic!("not ended"),
            Err(ended) => ended.reason().to_owned(),
        }
    }

    #[tokio::test]
    async fn a_client_or_token_that_ends_before_the_first_write_ends_the_import() {
        let mut left = admitted().await;
        drop(left.client);
        let why = reason(left.copy.until(std::future::pending::<()>()).await);
        assert!(why.contains("the client went away"), "{why}");
        let mut revoked = admitted().await;
        revoked.revoked.cancel();
        let why = reason(revoked.copy.until(std::future::pending::<()>()).await);
        assert!(why.contains("API token t was revoked"), "{why}");
        for Admitted {
            store, mut copy, ..
        } in [
            Admitted {
                client: mpsc::channel(1).1,
                ..left
            },
            revoked,
        ] {
            reason(copy.begin_writing(writing(0)).await);
            let record = stored(&store);
            assert!(record["copying"].get("writing").is_none(), "{record}");
        }
    }

    /// Begins to write, and has `end` end the import while the bucket hasn't
    /// yet answered. Returns why it ended.
    async fn ended_while_recording(
        copy: &mut Copy,
        store: &Shared,
        mut client: mpsc::Receiver<Bytes>,
        done: u64,
        end: impl FnOnce(mpsc::Receiver<Bytes>),
    ) -> Ended {
        let answers = store.lock().unwrap().answers.clone();
        let holding = answers.lock().await;
        let beginning = copy.begin_writing(writing(done));
        tokio::pin!(beginning);
        assert!(timeout(6 * SOON, &mut beginning).await.is_err());
        // The client knew before the bucket did.
        let line = client.try_recv().expect("a line");
        let line: Value = serde_json::from_slice(&line).unwrap();
        assert_eq!(line["phase"], "writing", "{line}");
        assert!(stored(store)["copying"]["writing"].is_object());
        end(client);
        drop(holding);
        match beginning.await {
            Ok(()) => panic!("not ended"),
            Err(ended) => ended,
        }
    }

    #[tokio::test]
    async fn who_ends_an_import_while_writing_is_recorded_has_nothing_written() {
        for revokes in [false, true] {
            let Admitted {
                supervisor,
                store,
                mut copy,
                client,
                revoked,
                stopping: _stopping,
            } = admitted().await;
            let mut kept = None;
            let end = |client| match revokes {
                true => {
                    kept = Some(client);
                    revoked.cancel();
                }
                false => drop(client),
            };
            let ended = ended_while_recording(&mut copy, &store, client, 0, end).await;
            let expected = ["the client went away", "was revoked"][usize::from(revokes)];
            assert!(ended.reason().contains(expected), "{}", ended.reason());
            let record = stored(&store);
            assert!(record["copying"].get("writing").is_none(), "{record}");
            let down = copy.finish(Some(ended), false).await;
            assert!(matches!(down, Err(Down::NotStarted(_))));
            assert!(!copying(&supervisor));
            drop(kept);
        }
    }

    #[tokio::test]
    async fn a_repeat_that_ends_while_writing_is_recorded_stays_held() {
        let mut import = admitted().await;
        assert!(import.copy.begin_writing(writing(1)).await.is_ok());
        let ended = Some(Ended::failed("the disk is full"));
        assert!(import.copy.finish(ended, false).await.is_err());
        let same = Admission::Import {
            created: 1,
            class: ClassId::new("shop", "Room"),
            plan: "0b".into(),
        };
        let (validity, stopping) = (Validity::revocable("t").0, import.stopping.subscribe());
        let admitted = (import.supervisor).admit_copy("shop", same, None, validity, stopping);
        let (mut copy, client) = admitted.unwrap_or_else(|_| panic!("refused"));
        let ended = ended_while_recording(&mut copy, &import.store, client, 1, drop).await;
        let down = copy.finish(Some(ended), false).await;
        assert!(matches!(down, Err(Down::Held(why)) if why == "the disk is full"));
        let record = stored(&import.store);
        assert_eq!(record["copying"]["writing"]["done"], 1, "{record}");
    }

    #[tokio::test]
    async fn an_import_that_writes_needs_neither_client_nor_token() {
        let mut import = admitted().await;
        assert!(import.copy.begin_writing(writing(0)).await.is_ok());
        // A client that takes nothing holds nothing up.
        let line = || Bytes::from_static(b"{\"control\":\"progress\"}\n");
        let started = Instant::now();
        for _ in 0..2 * BODY_CHUNKS {
            assert!(import.copy.send(line()).await.is_ok());
        }
        let owed = import.copy.report(json!({ "control": "error" })).await;
        assert!(!owed.is_empty());
        assert!(started.elapsed() < PROGRESS_INTERVAL);

        import.revoked.cancel();
        drop(import.client);
        assert!(import.copy.until(tokio::time::sleep(SOON)).await.is_ok());
        assert!(import.copy.send(line()).await.is_ok());

        // A DELETE and a stop end it as before.
        import.stopping.send_replace(true);
        let why = reason(import.copy.until(std::future::pending::<()>()).await);
        assert!(why.contains("organismd is stopping"), "{why}");
        let deleting = |entry: &mut super::super::Entry| entry.operators.send_replace(true);
        assert!(import.supervisor.copied_entry("shop", 1, deleting).is_ok());
        let why = reason(import.copy.until(std::future::pending::<()>()).await);
        assert!(why.contains("being deleted"), "{why}");
    }

    #[tokio::test]
    async fn a_slow_client_gets_the_last_lines_in_order() {
        let mut import = admitted().await;
        assert!(import.copy.begin_writing(writing(0)).await.is_ok());
        let line = || Bytes::from_static(b"{\"control\":\"progress\"}\n");
        for _ in 0..2 * BODY_CHUNKS {
            assert!(import.copy.send(line()).await.is_ok());
        }
        let body = import.copy.watched.body.clone();
        let last = b"{\"control\":\"imported\"}\n{\"control\":\"done\"}\n";
        let handed = tokio::spawn(async move { hand_over(&body, last.to_vec()).await });
        // The App starts meanwhile.
        assert!(!matches!(
            import.copy.finish(None, false).await,
            Err(Down::Held(_))
        ));
        tokio::time::sleep(SOON).await;
        assert!(!handed.is_finished());
        let mut lines = Vec::new();
        while let Some(chunk) = import.client.recv().await {
            lines.push(chunk);
        }
        assert_eq!(lines.len(), BODY_CHUNKS + 1);
        assert_eq!(lines.last().unwrap()[..], last[..]);
    }

    #[tokio::test]
    async fn an_import_that_wrote_nothing_leaves_no_mark() {
        let import = admitted().await;
        let ended = Some(Ended::failed("the client went away"));
        let down = import.copy.finish(ended, false).await;
        assert!(matches!(down, Err(Down::NotStarted(_))));
        assert!(!copying(&import.supervisor));
        let record = stored(&import.store);
        assert!(record.get("copying").is_none(), "{record}");
    }

    #[tokio::test]
    async fn only_a_complete_import_that_wrote_lets_the_app_go() {
        let mut import = admitted().await;
        assert!(import.copy.begin_writing(writing(0)).await.is_ok());
        import.copy.wrote_object().await;
        let refused = refused("write", "0a", "table \"alice\" is full");
        let down = import.copy.finish(Some(refused), false).await;
        let held = "object 0a: the copier could not write it";
        assert!(matches!(down, Err(Down::Held(why)) if why == held));
        // Less than ten seconds after the first write.
        assert_eq!(stored(&import.store)["copying"]["writing"]["done"], 1);
        let refusal = |supervisor: &Supervisor| {
            let apps = supervisor.apps.lock().unwrap();
            let copy = apps["shop"].copying.as_ref().expect("a mark");
            (copy.held.clone(), copy.refusal("shop"))
        };
        let (_, why) = refusal(&import.supervisor);
        assert!(
            why.unwrap()
                .contains("at least 1 of 3: object 0a: the copier could")
        );

        let mut import = admitted().await;
        assert!(import.copy.begin_writing(writing(0)).await.is_ok());
        import.copy.finish(None, false).await.err();
        assert!(!copying(&import.supervisor));
        let record = stored(&import.store);
        assert!(record.get("copying").is_none(), "{record}");
    }

    #[tokio::test]
    async fn only_the_same_import_repeats_one_that_failed() {
        let mut import = admitted().await;
        assert!(import.copy.begin_writing(writing(0)).await.is_ok());
        import.copy.wrote_object().await;
        let id = import.copy.id.clone();
        let ended = Some(Ended::failed("the disk is full"));
        assert!(import.copy.finish(ended, false).await.is_err());
        let admit = |created, plan: &str| {
            import.supervisor.admit_copy(
                "shop",
                Admission::Import {
                    created,
                    class: ClassId::new("shop", "Room"),
                    plan: String::from(plan),
                },
                None,
                Validity::revocable("t").0,
                import.stopping.subscribe(),
            )
        };
        let failed = || {
            let apps = import.supervisor.apps.lock().unwrap();
            let copy = apps["shop"].copying.as_ref().expect("a mark");
            assert_eq!(copy.mark.writing, Some(writing(1)));
            copy.failed.clone()
        };
        assert!(admit(1, "0c").is_err());
        assert!(admit(2, "0b").is_err());
        // The App may have left the token's Scope during the upload.
        let scope: Scope =
            serde_json::from_value(json!({ "stack": "Shop", "stages": ["*"] })).unwrap();
        let same = Admission::Import {
            created: 1,
            class: ClassId::new("shop", "Room"),
            plan: "0b".into(),
        };
        let out_of_scope = import.supervisor.admit_copy(
            "shop",
            same,
            Some(&scope),
            Validity::revocable("t").0,
            import.stopping.subscribe(),
        );
        let Err(refused) = out_of_scope else {
            panic!("admitted");
        };
        let status = axum::response::IntoResponse::into_response(refused).status();
        assert_eq!(status, StatusCode::FORBIDDEN);
        assert_eq!(failed().as_deref(), Some("the disk is full"));
        let Ok((copy, _client)) = admit(1, "0b") else {
            panic!("refused");
        };
        assert_eq!((&copy.id[..], copy.repeats), (&id[..], Some(1)));
        assert_eq!(failed(), None);
        assert!(admit(1, "0b").is_err(), "two at once");
        // Given up before the copier came, it leaves the App held as it was.
        copy.withdraw();
        assert_eq!(failed().as_deref(), Some("the disk is full"));
        let Ok((mut copy, _client)) = admit(1, "0b") else {
            panic!("refused");
        };
        assert!(copy.begin_writing(writing(1)).await.is_ok());
        assert!(!matches!(
            copy.finish(None, false).await,
            Err(Down::Held(_))
        ));
        assert!(!copying(&import.supervisor));
    }

    #[tokio::test]
    async fn a_delete_finds_the_mark_of_the_import_it_ended() {
        let mut import = admitted().await;
        assert!(import.copy.begin_writing(writing(0)).await.is_ok());
        let deleting = |entry: &mut super::super::Entry| entry.operators.send_replace(true);
        assert!(import.supervisor.copied_entry("shop", 1, deleting).is_ok());
        let down = import.copy.finish(Some(Ended::Deleted), false).await;
        assert!(matches!(down, Err(Down::NotStarted(why)) if why.contains("being deleted")));
        assert!(copying(&import.supervisor));
        assert!(stored(&import.store)["copying"]["writing"].is_object());
        assert!(import.supervisor.refuse_held_delete("shop").is_ok());
    }

    /// A discard for an App held since an import of it ended.
    async fn discarding() -> Admitted {
        let mut import = admitted().await;
        assert!(import.copy.begin_writing(writing(1)).await.is_ok());
        let ended = Some(Ended::failed("the disk is full"));
        assert!(import.copy.finish(ended, false).await.is_err());
        let (validity, revoked) = Validity::revocable("t");
        let stopping = import.stopping.subscribe();
        let admitted =
            (import.supervisor).admit_copy("shop", Admission::Held, None, validity, stopping);
        let (copy, client) = admitted.unwrap_or_else(|_| panic!("refused"));
        Admitted {
            copy,
            client,
            revoked,
            ..import
        }
    }

    fn refusal(supervisor: &Supervisor) -> Option<String> {
        let apps = supervisor.apps.lock().unwrap();
        apps["shop"].copying.as_ref()?.refusal("shop")
    }

    #[tokio::test]
    async fn a_discard_is_admitted_once_and_only_for_a_held_app() {
        let discard = discarding().await;
        let again = || {
            let stopping = discard.stopping.subscribe();
            let admitted = (discard.supervisor).admit_copy(
                "shop",
                Admission::Held,
                None,
                Validity::default(),
                stopping,
            );
            match admitted {
                Err(OperatorError::Failure(Error::Conflict(why))) => why,
                _ => panic!("no conflict"),
            }
        };
        assert!(again().contains("another exclusive operation"));
        let held = |supervisor: &Supervisor| supervisor.hold_copy("shop", 1, "no exit was seen");
        assert!(held(&discard.supervisor).is_ok());
        assert!(again().contains("no exit was seen"));
        let none = |entry: &mut Entry| entry.copying = None;
        assert!(discard.supervisor.copied_entry("shop", 1, none).is_ok());
        assert!(again().contains("no failed import to discard"));
    }

    #[tokio::test]
    async fn a_discard_that_ends_early_leaves_the_app_held_as_it_was() {
        let why = "at least 1 of 3: the disk is full.";
        let mut discard = discarding().await;
        assert!(refusal(&discard.supervisor).is_none());
        discard.copy.withdraw();
        assert!(refusal(&discard.supervisor).unwrap().contains(why));

        // Before it empties anything the client ends it, and not from then on.
        discard = discarding().await;
        discard.revoked.cancel();
        assert!(reason(discard.copy.begin_emptying(1)).contains("revoked"));
        discard = discarding().await;
        assert!(discard.copy.begin_emptying(1).is_ok());
        discard.revoked.cancel();
        drop(discard.client);
        assert!(discard.copy.until(tokio::time::sleep(SOON)).await.is_ok());
        let ended = Some(Ended::failed("the copier exited"));
        let down = discard.copy.finish(ended, false).await;
        assert!(matches!(down, Err(Down::Held(why)) if why == "the disk is full"));
        assert!(refusal(&discard.supervisor).unwrap().contains(why));
        let record = stored(&discard.store);
        assert_eq!(record["copying"]["writing"]["done"], 1, "{record}");
    }

    #[tokio::test]
    async fn a_complete_discard_ends_the_hold() {
        let mut discard = discarding().await;
        assert!(discard.copy.begin_emptying(0).is_ok());
        discard.copy.finish(None, false).await.err();
        assert!(!copying(&discard.supervisor));
        let record = stored(&discard.store);
        assert!(record.get("copying").is_none(), "{record}");
    }

    #[tokio::test]
    async fn an_import_whose_copier_may_run_is_held_and_then_failed_or_let_go() {
        for complete in [false, true] {
            let mut import = admitted().await;
            assert!(import.copy.begin_writing(writing(0)).await.is_ok());
            import.copy.unconfirmed = true;
            let ended = (!complete).then(|| Ended::failed("the disk is full"));
            assert!(import.copy.finish(ended, true).await.is_err());
            let apps = import.supervisor.apps.lock().unwrap();
            let copy = apps["shop"].copying.as_ref().expect("a mark");
            assert!(copy.held.is_some());
            assert_eq!(copy.mark.unfinished().is_none(), complete);
            let failed = copy.failed.as_deref();
            assert_eq!(failed, (!complete).then_some("the disk is full"));
            let record = stored(&import.store);
            assert_eq!(record["copying"].get("writing").is_none(), complete);
        }
    }

    #[test]
    fn a_copier_makes_room_only_if_its_files_are_worth_it() {
        let gib = 1 << 30;
        assert!(!is_tight(3 * gib, gib, 4 * gib));
        assert!(is_tight(3 * gib - 1, gib, 4 * gib));
        assert!(is_tight(0, 0, WORTH_SPACE));
        assert!(!is_tight(0, gib, WORTH_SPACE - 1));
        // Others made room meanwhile.
        assert!(!is_tight(gib, gib, 0));
    }

    #[test]
    fn a_control_line_is_told_by_its_first_bytes_and_is_short() {
        // The worst that JSON makes of a character takes six bytes.
        let reason = "\u{1}".repeat(5000);
        let line = control(&json!({ "a": 1, "control": "error", "message": cut(&reason) }));
        let mut lines = Lines::default();
        let mut rest = &line[..];
        assert!(matches!(
            lines.next(&mut rest),
            Ok(Some(Piece::Record(Kind::Control, whole))) if *whole == line[..]
        ));
        let read: Value = objects::parse(&line).unwrap();
        assert_eq!(read["message"], reason[..MAX_REASON]);
    }

    #[test]
    fn only_the_client_is_told_what_an_error_quotes() {
        let secret = "key \"alice@example.com\"";
        for ended in [
            refused("export", "0a", secret),
            malformed("0a", secret),
            anyhow::anyhow!("{secret}").into(),
        ] {
            assert!(ended.reason().contains(secret));
            assert!(!ended.logged().contains("alice"), "{}", ended.logged());
        }
        assert!(
            refused("export", "0a", secret)
                .logged()
                .contains("object 0a")
        );
        assert!(malformed("0a", secret).logged().contains("object 0a"));
    }
}
