//! The export of a class: the App stops, a copier reads its objects out, and
//! the App starts again. A task owns it, never the request it answers.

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
use super::super::{Deletion, Error, Supervisor, busy, live_in, not_found};
use super::class::Class;
use super::launch::NotStarted;
use super::{CopyState, Phase, Progress, list};
use crate::access::{Scope, Validity, reach_app};
use crate::app_config::ClassId;
use crate::objects::{self, Kind, Lines, ObjectEnd, Piece, Tally};
use crate::registry::{CopyOperation, Copying, Deployed, Record};
use crate::state::Authority;
use crate::{token, workerd};

/// How many chunks wait for the client before the copier does.
const BODY_CHUNKS: usize = 4;
/// How often the client hears from a copy that has nothing else to send.
const PROGRESS_INTERVAL: Duration = Duration::from_secs(5);
/// How long the client may take nothing of what waits for it.
const CLIENT_STALL: Duration = Duration::from_secs(60);
/// How long the copier may send nothing of what it was asked for.
const COPIER_IDLE: Duration = Duration::from_secs(60);
/// workerd cuts an alarm handler off after 15 minutes, and with it the read of
/// its object. The copier holds every due alarm in its handler, so a fresh one
/// takes over before that.
const COPIER_MAX_AGE: Duration = Duration::from_secs(600);
/// How often an object is tried again that its last Instance may still hold.
const RETRY_INTERVAL: Duration = Duration::from_secs(1);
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
enum Ended {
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
    },
}

impl Ended {
    /// A failure in organismd's own words, which name no data of the App.
    fn failed(reason: impl Into<String>) -> Self {
        let reason = reason.into();
        Self::Failed {
            logged: reason.clone(),
            reason,
        }
    }

    /// A failure whose `reason` only the client may read.
    fn told(logged: impl Into<String>, reason: impl Into<String>) -> Self {
        Self::Failed {
            logged: logged.into(),
            reason: reason.into(),
        }
    }

    /// What the client is told.
    fn reason(&self) -> &str {
        match self {
            Self::Deleted => "the App is being deleted",
            Self::Stopping => "organismd is stopping",
            Self::Fenced => "organismd no longer holds the Bucket lease",
            Self::Failed { reason, .. } => reason,
        }
    }

    /// What organismd logs.
    fn logged(&self) -> &str {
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

/// What ends a copy from outside.
#[derive(Clone)]
struct Watched {
    supervisor: Arc<Supervisor>,
    /// A DELETE waits until every receiver is gone.
    operators: watch::Receiver<bool>,
    stopping: watch::Receiver<bool>,
    validity: Validity,
    body: mpsc::Sender<Bytes>,
}

impl Watched {
    async fn ended(mut self) -> Ended {
        tokio::select! {
            biased;
            () = self.supervisor.bucket.fence().cancelled() => Ended::Fenced,
            _ = self.operators.wait_for(|cancelled| *cancelled) => Ended::Deleted,
            _ = self.stopping.wait_for(|stopping| *stopping) => Ended::Stopping,
            () = self.supervisor.cleanup_stop.cancelled() => Ended::Stopping,
            id = self.validity.ended() => {
                Ended::failed(format!("API token {id} was revoked or expired"))
            }
            () = self.body.closed() => Ended::failed("the client went away"),
        }
    }
}

/// An admitted export, which refuses every other change of its App.
struct Export {
    name: String,
    created: u64,
    record: Record,
    deployed: Deployed,
    watched: Watched,
    /// When the client was last sent a control line.
    told: Instant,
    /// Whether what the client was sent ends within a line.
    mid_line: bool,
    progress: Progress,
    tally: Tally,
    /// The App's last Instance, and then each copier after the other.
    last: Option<Arc<WorkerdInstance>>,
    /// Set once the last Instance can't be told to be gone.
    unconfirmed: bool,
    _roll: OwnedMutexGuard<()>,
    /// Keeps a stop waiting until the mark is settled.
    tracked: watch::Receiver<()>,
}

impl Supervisor {
    /// Stops App `name`, and sends the export of its class `class` as it is
    /// read, control lines between its own. Everything that can be refused
    /// while the App still serves is an error.
    pub(crate) async fn export_objects(
        self: &Arc<Self>,
        name: &str,
        class: &str,
        worker: Option<&str>,
        scope: Option<&Scope>,
        validity: Validity,
        stopping: watch::Receiver<bool>,
    ) -> Result<mpsc::Receiver<Bytes>, OperatorError> {
        let (body, sent) = mpsc::channel(BODY_CHUNKS);
        let id = token::hex(&token::random::<16>().map_err(Error::Internal)?);
        let export = {
            let mut apps = self.apps.lock().unwrap();
            // Check Scope before disclosing the App's state.
            let entry = apps.get(name).ok_or_else(|| not_found(name))?;
            reach_app(scope, name, entry.managed_by.as_ref())?;
            let entry = live_in(&apps, name)?;
            if *stopping.borrow() || self.refuse_while_closing().is_err() {
                return Err(Ended::Stopping.into());
            }
            let deployed = entry.deployed.clone().filter(|_| entry.is_workerd());
            let deployed = deployed.ok_or_else(|| {
                Error::Conflict(format!("App {name} has no Commit whose objects to export"))
            })?;
            let roll = (entry.roll_lock.clone().try_lock_owned()).map_err(|_| busy(name))?;
            let export = Export {
                name: name.to_owned(),
                created: entry.created,
                record: entry.record(),
                deployed,
                watched: Watched {
                    supervisor: self.clone(),
                    operators: entry.operators.subscribe(),
                    stopping,
                    validity,
                    body,
                },
                told: Instant::now(),
                mid_line: false,
                progress: Progress::default(),
                tally: Tally::default(),
                last: entry.workerd.clone(),
                unconfirmed: false,
                _roll: roll,
                tracked: self.workerd_tasks.subscribe(),
            };
            let entry = apps.get_mut(name).expect("live");
            entry.copying = Some(CopyState {
                mark: Copying {
                    id,
                    // Until the Artifacts say which Worker has it.
                    class: ClassId::new(worker.unwrap_or(name), class),
                    operation: CopyOperation::Export,
                },
                progress: Some(Progress::default()),
                held: None,
            });
            export
        };
        self.changed.notify_one();
        let (admit, admitted) = oneshot::channel();
        let (class, worker) = (class.to_owned(), worker.map(str::to_owned));
        tokio::spawn(export.run(class, worker, admit));
        // Nothing but a panic drops the sender.
        admitted
            .await
            .unwrap_or_else(|_| Err(Ended::failed("the export failed").into()))?;
        Ok(sent)
    }

    /// Refuses a DELETE that waited for the App's copy, once the Instance it
    /// left may still run and write the Prefix. The caller holds the Roll lock.
    pub(in crate::supervisor) fn refuse_held_delete(&self, name: &str) -> Result<(), Error> {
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
}

impl Export {
    async fn run(
        mut self,
        class: String,
        worker: Option<String>,
        admit: oneshot::Sender<Result<(), OperatorError>>,
    ) {
        let class = match self.mark(&class, worker.as_deref()).await {
            Ok(class) => class,
            Err(refused) => {
                self.withdraw();
                let _ = admit.send(Err(refused));
                return;
            }
        };
        // When the client has gone, so has the body, which ends the copy.
        let _ = admit.send(Ok(()));
        let shown = format!("the export of {} of App {}", class.id.class_name, self.name);
        println!("organismd: {shown} started");
        let stopped = self.watched.clone().ended().now_or_never();
        let (ended, stopped) = match stopped {
            Some(ended) => (Some(ended), false),
            None => (self.copy(&class).await.err(), true),
        };
        let mut owed = Vec::new();
        if let Some(ended) = &ended {
            eprintln!("organismd: {shown} failed: {}", ended.logged());
            owed = self
                .report(json!({ "control": "error", "message": cut(ended.reason()) }))
                .await;
        } else {
            println!("organismd: {shown} is whole; starting the App again");
        }
        let (body, tracked) = (self.watched.body.clone(), self.tracked.clone());
        let started = self.finish(ended, stopped).await;
        // A stop needn't wait for the client.
        drop(tracked);
        let done = match started {
            Ok(()) => json!({ "control": "done", "started": true }),
            Err(why) => json!({ "control": "done", "started": false, "startError": cut(&why) }),
        };
        owed.extend_from_slice(&control(&done));
        let _ = timeout(CLIENT_STALL, body.send(owed.into())).await;
    }

    fn supervisor(&self) -> Arc<Supervisor> {
        self.watched.supervisor.clone()
    }

    /// Finds the class and records the mark, while the App still serves.
    async fn mark(&mut self, class: &str, worker: Option<&str>) -> Result<Class, OperatorError> {
        let supervisor = self.supervisor();
        let found = supervisor.class_to_copy(&self.record, &self.deployed, class, worker);
        let class = tokio::select! {
            biased;
            ended = self.watched.clone().ended() => return Err(ended.into()),
            found = found => found?,
        };
        supervisor.copied_entry(&self.name, self.created, |entry| {
            if let Some(copy) = &mut entry.copying {
                copy.mark.class = class.id.clone();
            }
        })?;
        let authority = Authority::new(None, self.watched.validity.clone());
        (supervisor.write_copy_mark(&self.name, self.created, &authority)).await?;
        Ok(class)
    }

    /// Ends a copy that the App wasn't stopped for.
    fn withdraw(self) {
        let supervisor = self.supervisor();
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

    /// Stops the App and sends everything but the last control line.
    async fn copy(&mut self, class: &Class) -> Result<(), Ended> {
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
        let mut ids = listed
            .await?
            .map_err(|error| Ended::told("its objects can't be listed", format!("{error:#}")))?;
        self.launch(class).await?;

        self.progress.objects = ids.len() as u64;
        self.enter(Phase::Inspecting);
        let mut kept = Vec::with_capacity(ids.len());
        for id in ids.drain(..) {
            self.refresh(class).await?;
            if !self.inspect(&id).await? {
                kept.push(id);
            }
            self.progress.objects_done += 1;
            self.show();
        }

        self.progress.objects = kept.len() as u64;
        self.progress.objects_done = 0;
        self.enter(Phase::Exporting);
        let header = objects::Header {
            format: objects::FORMAT,
            class: class.id.class_name.clone(),
            unique_key: class.unique_key.clone(),
            sqlite: class.sqlite,
            compatibility_date: class.compatibility_date.clone(),
            compatibility_flags: class.compatibility_flags.clone(),
            workerd: workerd::version().to_owned(),
            objects: kept.len() as u64,
        };
        let header = objects::line(&header).map_err(anyhow::Error::from)?;
        self.tally.bytes(&header);
        self.send(header.into()).await?;
        for id in &kept {
            self.refresh(class).await?;
            self.export(id).await?;
            self.progress.objects_done += 1;
            self.show();
        }
        let end = std::mem::take(&mut self.tally).end();
        let end = objects::line(&end).map_err(anyhow::Error::from)?;
        self.send(end.into()).await
    }

    /// Ends the mark and starts the App again, whatever became of the copy,
    /// unless the Instance before can't be told to be gone.
    async fn finish(mut self, ended: Option<Ended>, stopped: bool) -> Result<(), String> {
        let supervisor = self.supervisor();
        let (name, created) = (self.name.clone(), self.created);
        if matches!(ended, Some(Ended::Fenced)) || supervisor.bucket.fence().is_cancelled() {
            // The next organismd finds the mark.
            return Err(Ended::Fenced.reason().to_owned());
        }
        self.enter(Phase::Finishing);
        if stopped {
            if let Some(last) = self.last.clone()
                && self.waiting(last.finish_handoff()).await.is_err()
            {
                self.unconfirmed = true;
            }
            if self.unconfirmed {
                return Err(self.hold());
            }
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
            return Err(why);
        }
        if !stopped {
            let running = (self.last.as_ref()).is_some_and(|instance| instance.running());
            self.resume();
            return match running {
                true => Ok(()),
                false => Err("the App was not running".to_owned()),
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
                Err(why)
            }
        };
        supervisor.supervise_workerd(name, created, started.ok());
        result
    }

    /// Leaves the App stopped and marked until no Instance holds a lease in
    /// its Prefix, as an organismd does that finds the mark of an earlier one.
    fn hold(self) -> String {
        // The App's view and organismd's log show it, so it quotes no error.
        let why = "the exit of its last Instance could not be confirmed";
        let supervisor = self.supervisor();
        let (name, created) = (self.name.clone(), self.created);
        let _ = supervisor.hold_copy(&name, created, why);
        let tracked = self.tracked.clone();
        // A DELETE that waited is refused now.
        drop(self);
        let held = why.to_owned();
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
        // To completion, so that no launch is left half done.
        let launched =
            supervisor.launch_copier(&record, &deployed, class, last.as_deref(), tracked);
        let why = match self.waiting(launched).await {
            Ok(copier) => {
                self.last = Some(copier);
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

    fn copier(&self) -> Arc<WorkerdInstance> {
        self.last.clone().expect("the copier was started")
    }

    /// Replaces a copier that has grown old. Call it between two objects.
    async fn refresh(&mut self, class: &Class) -> Result<(), Ended> {
        let copier = self.copier();
        if copier.uptime() < copier_max_age() {
            return Ok(());
        }
        println!(
            "organismd: replacing the copier of App {} before object {} ({:?})",
            self.name,
            self.progress.objects_done + 1,
            self.progress.phase
        );
        self.retire(&copier).await?;
        self.launch(class).await
    }

    /// Whether the object holds nothing.
    async fn inspect(&mut self, id: &str) -> Result<bool, Ended> {
        #[derive(Deserialize)]
        struct Inspected {
            empty: bool,
        }
        let (status, body) = self.ask("inspect", id).await?;
        if status != StatusCode::OK {
            return Err(Ended::failed(format!(
                "object {id}: the copier answered {status}"
            )));
        }
        let answer = self.until(answer(id, body)).await??;
        let Inspected { empty } =
            serde_json::from_slice(&answer).map_err(|error| malformed(id, &error.to_string()))?;
        Ok(empty)
    }

    /// Sends the object's lines.
    async fn export(&mut self, id: &str) -> Result<(), Ended> {
        let (status, mut body) = self.ask("export", id).await?;
        if status == StatusCode::NO_CONTENT {
            return Err(Ended::failed(format!(
                "object {id} held data when it was inspected, and now holds none"
            )));
        }
        let malformed = |why: &str| malformed(id, why);
        let mut lines = Lines::default();
        let mut whole = false;
        loop {
            let copier = self.copier();
            let frame = async {
                tokio::select! {
                    biased;
                    frame = body.frame() => Ok(frame),
                    () = tokio::time::sleep(COPIER_IDLE) => Err(idle()),
                }
            };
            let Some(frame) = self.until(frame).await?? else {
                break;
            };
            let Ok(frame) = frame else {
                return Err(gone(&copier, id).await);
            };
            let Ok(chunk) = frame.into_data() else {
                continue;
            };
            let mut rest = &chunk[..];
            let mut sent = Vec::with_capacity(chunk.len());
            while let Some(piece) =
                (lines.next(&mut rest)).map_err(|error| malformed(&error.to_string()))?
            {
                if whole {
                    return Err(malformed("more than the object"));
                }
                match piece {
                    Piece::Bytes(bytes) => {
                        self.tally.bytes(bytes);
                        sent.extend_from_slice(bytes);
                    }
                    Piece::Record(Kind::ObjectEnd, line) => {
                        let end: ObjectEnd =
                            objects::parse(line).map_err(|error| malformed(&error.to_string()))?;
                        if end.id != id {
                            return Err(malformed("another object"));
                        }
                        self.tally.object(&end);
                        self.tally.bytes(line);
                        sent.extend_from_slice(line);
                        whole = true;
                    }
                    Piece::Record(Kind::Control, line) => {
                        let error: Value =
                            objects::parse(line).map_err(|error| malformed(&error.to_string()))?;
                        // What came before it is for nothing.
                        return Err(match error["message"].as_str() {
                            Some(message) => refused("export", id, message),
                            None => malformed("a control line that is no error"),
                        });
                    }
                    Piece::Record(..) => return Err(malformed("a line that is organismd's")),
                }
                if self.told.elapsed() >= PROGRESS_INTERVAL && sent.ends_with(b"\n") {
                    sent.extend_from_slice(&self.tell());
                }
            }
            if !sent.is_empty() {
                let bytes = sent.len() as u64;
                self.send(sent.into()).await?;
                self.progress.bytes += bytes;
            }
        }
        if !(whole && lines.between_lines()) {
            let copier = self.copier();
            return Err(match copier.running() {
                true => malformed("only part of it"),
                false => gone(&copier, id).await,
            });
        }
        Ok(())
    }

    /// Asks the copier to `operation` the object, again while its last
    /// Instance may still hold it. A refusal is an error.
    async fn ask(&mut self, operation: &str, id: &str) -> Result<(StatusCode, Incoming), Ended> {
        let lapse = Instant::now() + OWNERSHIP_LEASE;
        loop {
            let copier = self.copier();
            let uri = format!("/{operation}/{id}");
            let asked = async {
                let request = axum::http::Request::builder()
                    .method(Method::POST)
                    .uri(uri)
                    .header(hyper::header::HOST, "operator")
                    .body(axum::body::Body::empty())?;
                let socket = UnixStream::connect(&copier.operator_path).await?;
                crate::http::send_request(socket, request).await
            };
            let asked = self.until(timeout(COPIER_IDLE, asked)).await?;
            let response = match asked {
                Ok(Ok(response)) => response,
                Ok(Err(_)) => return Err(gone(&copier, id).await),
                Err(_) => return Err(idle()),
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
                || Instant::now() >= lapse
            {
                return Err(refused(operation, id, &why));
            }
            self.until(tokio::time::sleep(RETRY_INTERVAL)).await?;
        }
    }

    /// Waits for `work`, or until the copy has to end, telling the client
    /// meanwhile that it is still under way.
    async fn until<T>(&mut self, work: impl Future<Output = T>) -> Result<T, Ended> {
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

    /// [`Export::until`], for what must not be given up half-way.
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
    fn tell(&mut self) -> Bytes {
        self.told = Instant::now();
        self.show();
        self.supervisor().changed.notify_one();
        let mut line = json!({ "control": "progress" });
        let progress = serde_json::to_value(&self.progress).expect("numbers and a name");
        for (key, value) in progress.as_object().expect("a map") {
            line[key] = value.clone();
        }
        control(&line)
    }

    /// Starts `phase`, which the client and the App's view are told.
    fn enter(&mut self, phase: Phase) {
        self.progress.phase = phase;
        self.tick();
    }

    /// Puts the progress in the App's view.
    fn show(&self) {
        let _ = (self.watched.supervisor).copied_entry(&self.name, self.created, |entry| {
            if let Some(copy) = &mut entry.copying {
                copy.progress = Some(self.progress.clone());
            }
        });
    }

    /// Hands `bytes` of the file to the client.
    async fn send(&mut self, bytes: Bytes) -> Result<(), Ended> {
        let Some(&last) = bytes.last() else {
            return Ok(());
        };
        let body = &self.watched.body;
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
        let sent = self.watched.body.send(bytes.clone().into());
        match timeout(PROGRESS_INTERVAL, sent).await {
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

fn control(line: &Value) -> Bytes {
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
async fn answer(id: &str, body: Incoming) -> Result<Bytes, Ended> {
    let body = http_body_util::Limited::new(body, MAX_ANSWER);
    let body = timeout(COPIER_IDLE, body.collect())
        .await
        .map_err(|_| idle())?;
    let body = body.map_err(|error| malformed(id, &format!("no whole answer: {error}")))?;
    Ok(body.to_bytes())
}

/// The copier could not `operation` object `id`, for the reason `why` it gave.
fn refused(operation: &str, id: &str, why: &str) -> Ended {
    Ended::told(
        format!("object {id}: the copier could not {operation} it"),
        why,
    )
}

/// The copier sent `what`, which may quote it, about object `id`.
fn malformed(id: &str, what: &str) -> Ended {
    Ended::told(
        format!("object {id}: what the copier sent can't be read"),
        format!("object {id}: the copier sent {what}"),
    )
}

fn idle() -> Ended {
    Ended::failed(format!(
        "the Instance that copies sent nothing for {}s",
        COPIER_IDLE.as_secs()
    ))
}

/// Why the copier broke a connection off.
async fn gone(copier: &WorkerdInstance, id: &str) -> Ended {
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
}

#[cfg(test)]
mod tests {
    use super::*;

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
