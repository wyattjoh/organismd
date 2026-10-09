//! Keeps each App's Nodes running and tears them down with the App.

mod assets;
pub(crate) mod backoff;
mod change;
mod commit;
mod containers;
mod events;
pub use commit::CommitSecrets;
mod resources;
mod status;

use std::collections::{BTreeMap, HashSet};
use std::net::{Ipv4Addr, SocketAddr, TcpListener};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use anyhow::Context;
use object_store::UpdateVersion;
use serde::Serialize;
use tokio::process::Child;
use tokio::sync::watch;
use tokio_util::sync::CancellationToken;

use crate::app::{App, ManagedBy};
use crate::bucket::Bucket;
use crate::celld::{Celld, Node, NodeSpec, Shutdown, log_line};
use crate::config::{Budget, PortRange};
use crate::lease;
use crate::registry::{self, Record, Registry};
use crate::secrets::{self, Broker, Issued};
use crate::state::{self, Claim};
use crate::tailscale::{AppService, ServiceView, Tailscaled};
use backoff::Backoff;

/// How long a Worker's secrets fetch may take, waiting for its App's broker
/// lock included, so a slow bucket fails it rather than holding it open.
const FETCH_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(5);

/// How often organismd tries to rewrite an App's Registry record after a
/// write to it failed or was abandoned.
const REPAIR_ATTEMPTS: usize = 3;

/// How often every running Node's health is checked for status.
const HEALTH_INTERVAL: Duration = Duration::from_secs(1);

const CLEANUP_FIRST_DELAY: Duration = Duration::from_secs(1);
const CLEANUP_MAX_DELAY: Duration = Duration::from_secs(60);

fn next_cleanup_delay(delay: Duration) -> Duration {
    (delay * 2).min(CLEANUP_MAX_DELAY)
}

/// The outer storage error carries request timings; compare its root cause
/// so equivalent failures do not become a new log event on every retry.
fn cleanup_log_reason(error: &Error) -> String {
    match error {
        Error::Internal(error) => error.root_cause().to_string(),
        _ => error.message(),
    }
}

/// Keep the relative retry time on the monotonic clock; wall time only
/// estimates an absolute timestamp for consumers of the existing field.
fn cleanup_retry_times(deadline: Instant, now: Instant, wall: SystemTime) -> (Option<u64>, u64) {
    let remaining = deadline.saturating_duration_since(now);
    let at = wall
        .checked_add(remaining)
        .and_then(|at| at.duration_since(UNIX_EPOCH).ok())
        .and_then(|duration| u64::try_from(duration.as_millis()).ok());
    (at, u64::try_from(remaining.as_millis()).unwrap_or(u64::MAX))
}

#[cfg(test)]
mod cleanup_tests {
    use super::*;

    #[tokio::test]
    async fn a_prepared_delete_refuses_a_replacement_before_its_first_poll() {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        listener.set_nonblocking(true).unwrap();
        let config = crate::config::Config::parse(&format!(
            r#"{{"bucket":"test-delete","endpoint":"http://{}","celld":{{"version":"test"}},"budget":{{"memoryMb":2048,"placementWeight":64}}}}"#,
            listener.local_addr().unwrap()
        ))
        .unwrap();
        let credentials = crate::config::Credentials {
            access_key_id: "test".to_string(),
            secret_access_key: "test".to_string(),
            session_token: None,
        };
        let bucket = Bucket::new(&config, &credentials).unwrap();
        let supervisor = Arc::new(Supervisor::new(
            Celld::new(&config, credentials).unwrap(),
            bucket.clone(),
            config.bucket.clone(),
            config.data_dir.clone(),
            config.budget.clone(),
            Registry::new(bucket.clone()),
            Arc::new(Broker::new(bucket, None, None)),
        ));
        let entry = |created| {
            let record: Record = serde_json::from_value(serde_json::json!({
                "app": { "name": "shop" },
                "created": created,
                "generation": 0,
                "port": 1
            }))
            .unwrap();
            Entry::new(record)
        };
        supervisor
            .apps
            .lock()
            .unwrap()
            .insert("shop".to_string(), entry(1));
        // This is the production path used by delete() before it spawns the
        // owned future. Do not poll that future until the name is reused.
        let prepared = supervisor
            .prepare_delete("shop", None)
            .ok()
            .expect("the old App exists");
        supervisor
            .apps
            .lock()
            .unwrap()
            .insert("shop".to_string(), entry(2));
        let result = tokio::time::timeout(Duration::from_secs(1), prepared)
            .await
            .expect("a stale DELETE must not contact the bucket");
        assert!(matches!(
            result,
            Err(Error::Conflict(message)) if message.contains("deleted and created again")
        ));
        assert!(supervisor.apps.lock().unwrap()["shop"].deletion == Deletion::Live);
        assert!(
            listener
                .accept()
                .is_err_and(|error| error.kind() == std::io::ErrorKind::WouldBlock),
            "no tombstone request may reach storage"
        );
    }

    #[test]
    fn retry_remaining_uses_monotonic_time_even_when_wall_clock_moves() {
        let now = Instant::now();
        let wall = UNIX_EPOCH + Duration::from_secs(10_000);
        let deadline = now + Duration::from_secs(10);
        let (first_at, first_remaining) = cleanup_retry_times(deadline, now, wall);
        let (second_at, second_remaining) = cleanup_retry_times(
            deadline,
            now + Duration::from_secs(2),
            wall - Duration::from_secs(3600),
        );
        assert_eq!(first_remaining, 10_000);
        assert_eq!(second_remaining, 8_000);
        assert_eq!(first_at, Some(10_010_000));
        assert_eq!(second_at, Some(6_408_000));
    }

    #[test]
    fn retry_delay_doubles_and_stays_capped_without_an_attempt_limit() {
        let mut delay = CLEANUP_FIRST_DELAY;
        let first: Vec<u64> = (0..9)
            .map(|_| {
                let seconds = delay.as_secs();
                delay = next_cleanup_delay(delay);
                seconds
            })
            .collect();
        assert_eq!(first, [1, 2, 4, 8, 16, 32, 60, 60, 60]);
        for _ in 0..100 {
            delay = next_cleanup_delay(delay);
            assert_eq!(delay, CLEANUP_MAX_DELAY);
        }
    }
}

/// How often a Node whose public port was taken is moved to a new one before
/// organismd gives up on it.
const PORT_COLLISION_RESTARTS: u32 = 3;

pub enum Error {
    Invalid(String),
    NotFound(String),
    Conflict(String),
    Internal(anyhow::Error),
}

pub struct Supervisor {
    celld: Celld,
    bucket: Bucket,
    bucket_name: String,
    /// The Organism's id, derived from its bucket.
    organism_id: String,
    data_dir: PathBuf,
    budget: Budget,
    /// Where every Node's public port comes from.
    port_range: PortRange,
    /// How long a Roll waits for the App's new Node to serve.
    roll_timeout: Duration,
    registry: Registry,
    /// Each App's Brokered secrets and App tokens.
    secrets: Arc<Broker>,
    apps: Mutex<BTreeMap<String, Entry>>,
    events: watch::Sender<Option<Arc<str>>>,
    events_started: AtomicBool,
    changed: Arc<tokio::sync::Notify>,
    /// Held across a create's or an update's check and Registry write, so no
    /// two creates of one name both write their record, and no two changes
    /// both fit the host budget only on their own.
    changing: tokio::sync::Mutex<()>,
    /// Per App name, the record to restore after a Registry write that
    /// failed or was abandoned and whose restoring failed too. The name's
    /// next write restores it first, and is refused until it can.
    unrepaired: Mutex<BTreeMap<String, Record>>,
    /// Set, under the `apps` lock, once organismd starts stopping; no Node is
    /// restarted after that.
    closing: AtomicBool,
    /// Cancels sleeping and in-flight background cleanup on shutdown.
    cleanup_stop: CancellationToken,
    /// Numbers each App incarnation as it is created, so work begun for a
    /// deleted App never applies to one created again under its name.
    created: AtomicU64,
    /// organismd's tailnet node, when it runs one.
    tailscale: Option<Arc<Tailscaled>>,
}

/// A tombstone remains delete-only after cleanup fails. If its write or
/// fallback repair is uncertain, cleanup must first establish a tombstone.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Deletion {
    Live,
    Active,
    Pending,
    Uncertain,
}

struct Entry {
    app: App,
    /// The stack and stage that manage the App, if a create named them.
    managed_by: Option<ManagedBy>,
    /// The App's one Node, once started.
    node: Option<Arc<Node>>,
    /// The App's Roll in progress, or the last one, should it have failed.
    roll: Option<Roll>,
    /// Why a restored App's Node could not start; retried with the crash
    /// backoff until it does.
    start_error: Option<String>,
    deletion: Deletion,
    created: u64,
    /// The generation of the App's Node; see [`Record::generation`].
    generation: u64,
    /// The Node's public port as the App's Registry record last named it.
    port: u16,
    /// The Version of the App's last Commit.
    version: Option<String>,
    /// The Artifact that Commit deployed, when known.
    artifact: Option<String>,
    /// The version of the App's Registry record as organismd last wrote it,
    /// which its next write must still find; `None` when unknown, such as
    /// after a restore or a failed write.
    stored: Option<UpdateVersion>,
    /// Held for the whole of a Commit or a change to the App's Nodes, so
    /// none of them overlap.
    commit: Arc<tokio::sync::Mutex<()>>,
    /// Tells the App's running operator commands to stop; each holds a
    /// receiver until its process is reaped.
    operators: watch::Sender<bool>,
    /// Only the Registry tombstone grants authority to retry cleanup.
    retry_delay: Duration,
    cleanup_failures: u64,
    /// In-memory diagnostics only; the Registry tombstone grants delete authority.
    cleanup_error: Option<String>,
    /// Root cause of the previous failure, without volatile request timings.
    cleanup_log_reason: Option<String>,
    next_cleanup_retry: Option<Instant>,
    /// Invalidates a sleeping retry when a manual DELETE or later failure
    /// takes ownership of this App's cleanup.
    cleanup_generation: u64,
}

/// A Roll of an App: the Node of the next generation, starting beside the
/// App's Node until it serves, or why the Roll failed.
struct Roll {
    generation: u64,
    /// The new Node while the Roll runs; gone once it failed.
    node: Option<Arc<Node>>,
    error: Option<String>,
}

/// A running celld operator command. Deleting its App kills it, and waits
/// until this is dropped before removing the Prefix.
pub struct Operator {
    pub child: Child,
    /// Flips to `true` when the App is being deleted.
    pub cancelled: watch::Receiver<bool>,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub struct AppView {
    pub name: String,
    /// Whoever created the App, as its create named them.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub owner: Option<String>,
    /// The stack and stage whose Stack lease a leased change must present.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub managed_by: Option<ManagedBy>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub memory_mb: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub placement_weight: Option<u64>,
    pub env: BTreeMap<String, String>,
    /// The App's Tailscale Service: the tags the App sets for it, and where
    /// the service stands while the App is live on a tailnet node.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tailscale: Option<AppServiceView>,
    pub deleting: bool,
    /// Latest cleanup failure for this incarnation, not durable authority.
    pub cleanup_error: Option<String>,
    /// Estimated retry deadline in Unix milliseconds, projected from a monotonic timer.
    pub next_cleanup_retry: Option<u64>,
    /// Time left on that monotonic timer, in milliseconds.
    pub cleanup_retry_remaining_ms: Option<u64>,
    /// Why a restored App's Node could not start, while it is retried.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub start_error: Option<String>,
    /// The Version of the App's last Commit.
    pub version: Option<String>,
    /// The Artifact that Commit deployed; `null` when the Version was
    /// adopted from celld, so organismd can't say.
    pub artifact: Option<String>,
    /// The public port of the App's Node, which its Tailscale Service
    /// proxies to on loopback and an external ingress follows.
    pub port: u16,
    /// The App's Node, and during a Roll the new one starting beside it.
    pub nodes: Vec<NodeView>,
    /// A Roll in progress, or the last one, should it have failed.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub roll: Option<RollView>,
}

/// An App's Roll in its view.
#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub struct RollView {
    /// `rolling` while the new Node starts beside the old one, which keeps
    /// serving; `failed` once the new Node didn't serve and was stopped.
    pub state: RollState,
    /// The new Node's generation.
    pub generation: u64,
    /// How far the two Nodes overcommit the host's memory budget while
    /// both run: the old Node's share, which the new one also takes.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub overcommit_mb: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub enum RollState {
    Rolling,
    Failed,
}

/// An App's Tailscale Service in its view.
#[derive(Default, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct AppServiceView {
    /// The tags the App sets for its service, in place of the daemon's
    /// `serviceTags`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tags: Option<Vec<String>>,
    /// The service's name, URL, state and latest error, when the App is
    /// live and organismd runs a tailnet node. In-memory diagnostics only.
    #[serde(flatten)]
    pub service: Option<ServiceView>,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub struct NodeView {
    pub name: String,
    pub id: String,
    /// The Node's generation, which names it and its data directory.
    pub generation: u64,
    pub pid: u32,
    pub public_port: u16,
    /// Unknown until celld announces it, which it does once the App has a
    /// Deployment.
    pub internal_port: Option<u16>,
    pub running: bool,
    pub healthy: bool,
    pub exit_code: Option<i32>,
    pub error: Option<String>,
    /// How often organismd restarted the Node after it exited on its own.
    pub restarts: u32,
    /// The Node's share of the host, as it started with it.
    pub memory_mb: Option<u64>,
    pub placement_weight: Option<u64>,
    /// How long the Node has been running; `None` once it exited.
    pub uptime_seconds: Option<u64>,
    /// Set while organismd waits out a backoff before restarting the Node.
    pub backoff: Option<BackoffView>,
    /// What celld itself reports about the Node. Only status reads it.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub celld: Option<status::CelldView>,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub struct BackoffView {
    /// The whole backoff this restart waits out.
    pub delay_ms: u64,
    /// What is left of it.
    pub remaining_ms: u64,
}

impl Supervisor {
    pub fn new(
        celld: Celld,
        bucket: Bucket,
        bucket_name: String,
        data_dir: PathBuf,
        budget: Budget,
        registry: Registry,
        secrets: Arc<Broker>,
    ) -> Self {
        Self {
            celld,
            bucket,
            bucket_name,
            organism_id: String::new(),
            data_dir,
            budget,
            port_range: PortRange::default(),
            roll_timeout: Duration::from_secs(120),
            registry,
            secrets,
            apps: Mutex::new(BTreeMap::new()),
            events: watch::channel(None).0,
            events_started: AtomicBool::new(false),
            changed: Arc::new(tokio::sync::Notify::new()),
            changing: tokio::sync::Mutex::new(()),
            unrepaired: Mutex::default(),
            closing: AtomicBool::new(false),
            cleanup_stop: CancellationToken::new(),
            created: AtomicU64::new(0),
            tailscale: None,
        }
    }

    /// Picks every Node's public port from `range`.
    pub fn with_port_range(mut self, range: PortRange) -> Self {
        self.port_range = range;
        self
    }

    /// Gives a Roll's new Node `timeout` to serve.
    pub fn with_roll_timeout(mut self, timeout: Duration) -> Self {
        self.roll_timeout = timeout;
        self
    }

    /// Reports `id` as the Organism's id.
    pub fn with_organism_id(mut self, id: String) -> Self {
        self.organism_id = id;
        self
    }

    /// Reports the tailnet node in status, gives each live App a Tailscale
    /// Service on it, and routes each App's service name to it.
    pub fn with_tailscale(mut self, tailscale: Option<Arc<Tailscaled>>) -> Self {
        if let Some(tailscale) = &tailscale {
            tailscale.notify(self.changed.clone());
        }
        self.tailscale = tailscale;
        self
    }

    /// `view` with its live App's Tailscale Service, when there is one.
    /// Called without the `apps` lock held.
    fn with_service(&self, mut view: AppView) -> AppView {
        if let Some(tailscale) = self.tailscale.as_ref().filter(|_| !view.deleting) {
            view.tailscale.get_or_insert_default().service = Some(tailscale.service(&view.name));
        }
        view
    }

    /// Records the App in the Registry and starts its Nodes. They wait for
    /// the App's first Deployment. Refused when its limits don't fit the
    /// host budget. Other Apps' Nodes keep their share until they next
    /// start, so a create never interrupts another App. A create that
    /// presents a Stack lease is refused unless it is live, and makes its
    /// stack and stage the App's managers.
    pub async fn create(
        self: &Arc<Self>,
        app: App,
        claim: Option<Claim>,
    ) -> Result<AppView, Error> {
        let app = app.validated().map_err(Error::Invalid)?;
        self.check_tailscale(&app)?;
        let _changing = self.changing.lock().await;
        self.refuse_while_closing()?;
        // The Node's public port is picked before the record is written, so
        // the record names it from the start.
        let port = {
            let apps = self.apps.lock().unwrap();
            conflict(&apps, &app.name)?;
            self.check_budget(&apps, &app)?;
            self.pick_public_port(&allocated_ports(&apps), None)
                .map_err(|error| start_failed(&app.name, error))?
                .port()
        };
        let name = app.name.clone();
        let record = Record {
            app,
            managed_by: claim.as_ref().map(|claim| claim.managed_by.clone()),
            version: None,
            artifact: None,
            created: self.next_created(),
            generation: 0,
            port,
            deleting: false,
            deleted: false,
            nonce: String::new(),
            stored: None,
        };
        // A record left by an App that failed to restore stays as it was
        // should the write fail; without one, or with one that no longer
        // reads as a record and so restores nothing, a tombstone finishes
        // the new App off, should its write land after it was refused. A
        // repair still pending for the name goes first, under the changing
        // lock, so the record read is the repaired one and never a refused
        // write that landed late, which this create's own repair would
        // otherwise write back.
        self.finish_repair(&name).await?;
        let fallback = match self.registry.get(&name).await {
            Ok(Some(stale)) => stale,
            Ok(None) => Record {
                deleting: true,
                ..record.clone()
            },
            Err(error) => return Err(Error::Internal(error)),
        };
        let stored = self.write_record(&record, claim.as_ref(), fallback).await?;
        let started = self
            .start(record.clone(), true)
            .map(|view| self.with_service(view));
        match &started {
            Ok(_) => {
                if let Some(entry) = self.apps.lock().unwrap().get_mut(&name) {
                    entry.stored = Some(stored);
                }
                self.publish_services();
            }
            Err(_) => {
                let deleted = Record {
                    deleted: true,
                    ..record
                };
                if let Err(error) = self.write_record(&deleted, None, deleted.clone()).await {
                    eprintln!(
                        "organismd: App {name} failed to start and stays in the Registry: {}",
                        error.message()
                    );
                }
            }
        }
        started
    }

    /// Starts the Nodes of every App the Registry holds, and finishes the
    /// delete of every App whose record is a tombstone. An App that fails to
    /// start is reported and skipped; it stays in the Registry. Stops once
    /// the Bucket lease's fence fires.
    pub async fn restore(self: &Arc<Self>, mut records: Vec<Record>) {
        // New Apps number above every restored one, deleted ones included,
        // so no incarnation number is ever reused.
        if let Some(newest) = records.iter().map(|record| record.created).max() {
            self.created.fetch_max(newest + 1, Ordering::SeqCst);
        }
        records.retain(|record| !record.deleted);
        // A Commit interrupted after celld published its Deployment (a crash,
        // a lost lease, or a Registry write that failed) leaves the record
        // behind what the App serves; the served Deployment wins.
        for record in records.iter_mut().filter(|record| !record.deleting) {
            self.adopt_served_version(record).await;
        }
        // Every live App is tracked before any Node starts, so each Node's
        // share of the host counts every App.
        {
            let mut apps = self.apps.lock().unwrap();
            for record in &records {
                let entry = Entry::new(record.clone());
                apps.insert(record.app.name.clone(), entry);
            }
            // A budget lowered since they were created. Apps with limits
            // still get them; an App without one that is left nothing
            // fails to start.
            if let Err(error) = resources::check(&self.budget, &live(&apps).collect::<Vec<_>>()) {
                eprintln!("organismd: the restored Apps don't fit the host budget: {error}");
            }
        }
        for record in records {
            if self.registry.fence().is_cancelled() {
                return;
            }
            let name = record.app.name.clone();
            if record.deleting {
                self.apps
                    .lock()
                    .unwrap()
                    .get_mut(&name)
                    .expect("tracked")
                    .deletion = Deletion::Active;
                match self.finish_delete(&record).await {
                    Ok(()) => {
                        self.apps.lock().unwrap().remove(&name);
                        println!("organismd: finished deleting App {name}");
                    }
                    Err(error) => self.schedule_cleanup(&name, record.created, &error),
                }
                continue;
            }
            let mut apps = self.apps.lock().unwrap();
            if self.closing.load(Ordering::SeqCst) {
                return;
            }
            match self.start_node(&mut apps, &name) {
                Ok(()) => println!("organismd: restored App {name}"),
                Err(error) => {
                    // Kept, with the error in status, and retried like a
                    // Node that failed to restart.
                    let message = error.message();
                    eprintln!("organismd: could not restore App {name}: {message}");
                    let entry = apps.get_mut(&name).expect("tracked");
                    entry.start_error = Some(message);
                    self.retry_start(name, entry.created);
                    self.changed.notify_one();
                }
            }
        }
        self.publish_services();
    }

    /// Starts the Nodes of the App its record names and tracks them. A
    /// `fresh` App starts from nothing; a restored one keeps its Nodes' data
    /// directories.
    fn start(self: &Arc<Self>, record: Record, fresh: bool) -> Result<AppView, Error> {
        let name = record.app.name.clone();
        let mut apps = self.apps.lock().unwrap();
        self.refuse_while_closing()?;
        conflict(&apps, &name)?;

        // A new App starts from nothing, even if an earlier App of the same
        // name left data behind.
        if fresh {
            remove_dir(&self.app_dir(&name)).map_err(Error::Internal)?;
        } else {
            self.prune_generations(&name, record.generation);
        }
        apps.insert(name.clone(), Entry::new(record));
        self.changed.notify_one();
        match self.start_node(&mut apps, &name) {
            Ok(()) => Ok(apps[&name].view()),
            Err(error) => {
                apps.remove(&name);
                Err(error)
            }
        }
    }

    /// Starts the Node of an App tracked without one.
    fn start_node(
        self: &Arc<Self>,
        apps: &mut BTreeMap<String, Entry>,
        name: &str,
    ) -> Result<(), Error> {
        let port = apps[name].port;
        let node = Arc::new(
            self.spawn_node(apps, &apps[name].app, apps[name].generation, 0, Some(port))
                .map_err(|error| start_failed(name, error))?,
        );
        if node.public.port() != port {
            log_line(
                false,
                &format!("[{name}/{}]", node.name),
                &format!(
                    "organism: started on public port {}, since {port} was taken",
                    node.public
                ),
            );
        }
        let entry = apps.get_mut(name).expect("tracked");
        entry.node = Some(node.clone());
        entry.start_error = None;
        if node.public.port() != port {
            self.record_port(name);
        }
        self.supervise(name.to_string(), node);
        Ok(())
    }

    /// Starts the Node of the restored App `name` (of incarnation `created`)
    /// that failed to start, after the crash backoff, until it starts or the
    /// App is gone, deleted, or has a Node by other means.
    fn retry_start(self: &Arc<Self>, name: String, created: u64) {
        let supervisor = Arc::downgrade(self);
        tokio::spawn(async move {
            let mut backoff = Backoff::default();
            loop {
                tokio::time::sleep(backoff.delay(None, Duration::ZERO)).await;
                let Some(supervisor) = supervisor.upgrade() else {
                    return;
                };
                if supervisor.registry.fence().is_cancelled() {
                    return;
                }
                let mut apps = supervisor.apps.lock().unwrap();
                if supervisor.closing.load(Ordering::SeqCst) {
                    return;
                }
                let waiting = apps.get(&name).is_some_and(|entry| {
                    entry.created == created
                        && entry.deletion == Deletion::Live
                        && entry.node.is_none()
                });
                if !waiting {
                    return;
                }
                match supervisor.start_node(&mut apps, &name) {
                    Ok(()) => {
                        println!("organismd: restored App {name}");
                        drop(apps);
                        supervisor.changed.notify_one();
                        supervisor.publish_services();
                        return;
                    }
                    Err(error) => {
                        let message = error.message();
                        eprintln!("organismd: could not restore App {name}: {message}");
                        apps.get_mut(&name).expect("checked above").start_error = Some(message);
                        supervisor.changed.notify_one();
                    }
                }
            }
        });
    }

    /// Points the App's service at its Node's new public port, then writes
    /// the port into its Registry record once it differs from the one
    /// recorded, so a restarted daemon starts the Node on it again. Waits
    /// out any Commit, change or create before the write. Callable with the
    /// `apps` lock held.
    pub(crate) fn record_port(self: &Arc<Self>, name: &str) {
        let supervisor = self.clone();
        let name = name.to_string();
        tokio::spawn(async move {
            supervisor.publish_services();
            let Ok((lock, created)) =
                supervisor.live_entry(&name, |entry| (entry.commit.clone(), entry.created))
            else {
                return;
            };
            let _committing = lock.lock().await;
            let _changing = supervisor.changing.lock().await;
            if supervisor.refuse_while_closing().is_err() {
                return;
            }
            let Ok(Some(record)) = supervisor.live_entry(&name, |entry| {
                let record = entry.record();
                (entry.created == created && record.port != entry.port).then_some(record)
            }) else {
                return;
            };
            if let Err(error) = supervisor.write_record(&record, None, record.clone()).await {
                log_line(
                    true,
                    &format!("[{name}]"),
                    &format!(
                        "organism: could not record public port {} in the Registry: {}",
                        record.port,
                        error.message()
                    ),
                );
            }
        });
    }

    /// Writes the App's Registry record, under the request's Stack lease
    /// when it presented one, only if the stored record is still the one
    /// organismd last wrote, and returns its new version. A write that fails
    /// or is abandoned may still land, so `fallback`, the record as it
    /// stands without the write, is written over it. Every write carries a
    /// fresh nonce and is conditional on the ETag last written, so the
    /// refused one, landing late, either lands first and is overwritten or
    /// finds the record changed and fails. For an initial delete, a live
    /// fallback is only safe when conditionally written against the original
    /// version: a committed tombstone must never be replaced with live data.
    /// If that proof fails, repair the tombstone instead. Should repair fail,
    /// the App's writes are refused until it succeeds.
    async fn write_record(
        &self,
        record: &Record,
        claim: Option<&Claim>,
        fallback: Record,
    ) -> Result<UpdateVersion, Error> {
        let name = &record.app.name;
        // Refused before anything is sent, there is nothing to repair.
        state::check(claim).await?;
        self.finish_repair(name).await?;
        let stored =
            (self.apps.lock().unwrap().get_mut(name)).and_then(|entry| entry.stored.take());
        let previous = stored.clone();
        let what = format!("the Registry record of App {name} was written");
        let written = state::fence(claim, &what, async {
            (self.registry.put(record, stored).await).map_err(|error| match registry::changed(&error) {
                true => Error::Conflict(format!(
                    "the Registry record of App {name} changed while it was being written; try again"
                )),
                false => Error::Internal(error),
            })
        })
        .await;
        let (stored, unrepaired, written) = match written {
            Ok(version) => (Some(version.clone()), None, Ok(version)),
            Err(error) if record.deleting && !fallback.deleting => {
                // Only the *original* version proves the tombstone did not
                // commit. A read-then-write fallback could overwrite a
                // tombstone whose response was lost. If conditional repair
                // fails or has no known version, establish a tombstone (or
                // leave that repair pending), never restore a live App.
                let live = match previous {
                    Some(version) => self.registry.put(&fallback, Some(version)).await,
                    None => Err(anyhow::anyhow!(
                        "no pre-delete Registry version to prove live"
                    )),
                };
                match live {
                    Ok(version) => (Some(version), None, Err(error)),
                    Err(_) => {
                        // Unlike a live fallback, this repair commits a
                        // delete. A lease lost during the first PUT cannot
                        // authorize another, unleased tombstone write.
                        match state::fence(claim, &what, async {
                            self.repair(record).await.map_err(Error::Internal)
                        })
                        .await
                        {
                            Ok(version) => (Some(version.clone()), None, Ok(version)),
                            Err(failure) => {
                                eprintln!(
                                    "organismd: could not ensure App {name}'s delete tombstone after an uncertain write; its next DELETE retries: {}",
                                    failure.message()
                                );
                                (None, Some(record.clone()), Err(error))
                            }
                        }
                    }
                }
            }
            Err(error) => match self.repair(&fallback).await {
                Ok(version) => (Some(version), None, Err(error)),
                Err(failure) => {
                    eprintln!(
                        "organismd: could not restore the Registry record of App {name} after a failed write; its next write retries: {failure:#}"
                    );
                    (None, Some(fallback), Err(error))
                }
            },
        };
        if let Some(entry) = self.apps.lock().unwrap().get_mut(name) {
            entry.stored = stored;
            if written.is_ok() && entry.created == record.created {
                entry.port = record.port;
            }
        }
        if let Some(unrepaired) = unrepaired {
            self.unrepaired
                .lock()
                .unwrap()
                .insert(name.clone(), unrepaired);
        }
        written
    }

    /// Restores the record a failed write left to restore, if any.
    async fn finish_repair(&self, name: &str) -> Result<(), Error> {
        let pending = self.unrepaired.lock().unwrap().get(name).cloned();
        let Some(pending) = pending else {
            return Ok(());
        };
        let version = self.repair(&pending).await.map_err(|failure| {
            Error::Internal(failure.context(format!(
                "the Registry record of App {name} is not yet restored after a failed write"
            )))
        })?;
        if let Some(entry) = self.apps.lock().unwrap().get_mut(name) {
            entry.stored = Some(version);
        }
        self.unrepaired.lock().unwrap().remove(name);
        Ok(())
    }

    /// Writes `record` over whatever a failed or abandoned write left.
    async fn repair(&self, record: &Record) -> anyhow::Result<UpdateVersion> {
        let mut attempt = 1;
        loop {
            match self.registry.put(record, None).await {
                Ok(version) => return Ok(version),
                Err(error) if attempt >= REPAIR_ATTEMPTS => return Err(error),
                Err(_) => attempt += 1,
            }
        }
    }

    pub fn get(&self, name: &str) -> Option<AppView> {
        let view = self.apps.lock().unwrap().get(name).map(Entry::view);
        view.map(|view| self.with_service(view))
    }

    /// Tells the tailnet node which Apps are live, so each, and only those,
    /// has a service, which tags each App's service carries, and the port of
    /// the App's Node it proxies to, and which Apps' deletes are running, so
    /// their services drain. Called without the `apps` lock held.
    pub(crate) fn publish_services(&self) {
        let Some(tailscale) = &self.tailscale else {
            return;
        };
        // An App whose delete is running drains: its Node may still be
        // finishing requests Serve proxied to it.
        let apps = (self.apps.lock().unwrap().values())
            .filter(|entry| matches!(entry.deletion, Deletion::Live | Deletion::Active))
            .map(|entry| {
                let service = AppService {
                    tags: (entry.app.tailscale.as_ref()).map(|tailscale| tailscale.tags.clone()),
                    port: entry.public_port(),
                    draining: entry.deletion == Deletion::Active,
                };
                (entry.app.name.clone(), service)
            })
            .collect();
        tailscale.set_services(apps);
    }

    /// Refuses an App that sets Tailscale settings when the Organism has no
    /// Tailscale, or that takes the API Service's name.
    pub(crate) fn check_tailscale(&self, app: &App) -> Result<(), Error> {
        if app.tailscale.is_some() && self.tailscale.is_none() {
            return Err(Error::Invalid(format!(
                "tailscale.tags: Tailscale is not enabled on this Organism, so App {} can't set service tags",
                app.name
            )));
        }
        let api_service = (self.tailscale.as_ref()).and_then(|tailscale| tailscale.api_service());
        if api_service == Some(app.name.as_str()) {
            return Err(Error::Conflict(format!(
                "App {0} would take the Tailscale Service svc:{0}, which is this Organism's API Service; choose another name",
                app.name
            )));
        }
        Ok(())
    }

    /// Every running Node of every App.
    pub fn nodes(&self) -> Vec<Arc<Node>> {
        self.apps
            .lock()
            .unwrap()
            .values()
            .filter_map(|entry| entry.node.clone().filter(|node| node.running()))
            .collect()
    }

    /// Checks every running Node's health once per interval, so status
    /// reports it fresh, for as long as the returned task runs.
    pub fn spawn_health_checks(self: &Arc<Self>) -> tokio::task::JoinHandle<()> {
        let supervisor = Arc::clone(self);
        tokio::spawn(async move {
            let mut interval = tokio::time::interval(HEALTH_INTERVAL);
            interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
            loop {
                interval.tick().await;
                let nodes = supervisor.nodes();
                futures::future::join_all(nodes.iter().map(|node| node.check_health())).await;
            }
        })
    }

    /// Kills and reaps the App's operator commands, marks the App deleted in
    /// the Registry, drains its Nodes, then deletes its data directories,
    /// Prefix, and record. A Commit in progress finishes first, so nothing is
    /// removed while celld deploy writes; marking the App deleting refuses
    /// new Commits and operator commands, and ends the running Commit's wait
    /// for its Nodes. A delete that presents a Stack lease is refused unless
    /// the lease is live and its stack and stage manage the App, checked
    /// before the App is marked deleting and again once the Commit ends.
    pub async fn delete(self: &Arc<Self>, name: &str, claim: Option<Claim>) -> Result<(), Error> {
        // The daemon owns the operation once it starts. Dropping the HTTP
        // request must not abandon an Active App after its durable tombstone
        // was written (or leave an ambiguous tombstone write unrepaired).
        tokio::spawn(self.prepare_delete(name, claim)?)
            .await
            .map_err(|error| Error::Internal(error.into()))?
    }

    /// Captures the addressed App before the owned task can be scheduled.
    /// This is synchronous: the returned future may not run until the name
    /// has been reused, so it must carry the original incarnation with it.
    fn prepare_delete(
        self: &Arc<Self>,
        name: &str,
        claim: Option<Claim>,
    ) -> Result<impl std::future::Future<Output = Result<(), Error>> + Send + 'static, Error> {
        let created = delete_target(&self.apps.lock().unwrap(), name)?;
        let supervisor = self.clone();
        let name = name.to_string();
        Ok(async move {
            supervisor
                .delete_incarnation(&name, claim, Some(created), None)
                .await
        })
    }

    async fn delete_incarnation(
        self: &Arc<Self>,
        name: &str,
        claim: Option<Claim>,
        expected_created: Option<u64>,
        expected_generation: Option<u64>,
    ) -> Result<(), Error> {
        let (managed_by, created) = self
            .apps
            .lock()
            .unwrap()
            .get(name)
            .map(|entry| (entry.managed_by.clone(), entry.created))
            .ok_or_else(|| not_found(name))?;
        if let Some(expected) = expected_created {
            check_delete_target(name, expected, created)?;
        }
        state::check_for(claim.as_ref(), name, managed_by.as_ref()).await?;
        let (commit, operators, pending, uncertain) = {
            let mut apps = self.apps.lock().unwrap();
            self.refuse_while_closing()?;
            let entry = apps.get_mut(name).ok_or_else(|| not_found(name))?;
            // The App checked above, not one created again under its name
            // meanwhile; once it is deleting, no other can take its name.
            check_delete_target(name, created, entry.created)?;
            if entry.deletion == Deletion::Active {
                return Err(Error::Conflict(format!(
                    "App {name} is already being deleted"
                )));
            }
            if expected_generation.is_some_and(|expected| {
                entry.deletion != Deletion::Pending || entry.cleanup_generation != expected
            }) {
                return Err(Error::Conflict(format!(
                    "App {name}'s cleanup retry was superseded"
                )));
            }
            let pending = entry.deletion == Deletion::Pending;
            let uncertain = entry.deletion == Deletion::Uncertain;
            entry.deletion = Deletion::Active;
            entry.next_cleanup_retry = None;
            entry.cleanup_generation = entry.cleanup_generation.wrapping_add(1);
            entry.operators.send_replace(true);
            (
                entry.commit.clone(),
                entry.operators.clone(),
                pending,
                uncertain,
            )
        };
        self.changed.notify_one();
        self.publish_services();
        let (_commit, ()) = tokio::join!(commit.lock(), operators.closed());
        // Read after the Commit ends: no Node is replaced once deleting is set.
        let Some((record, node)) = self.apps.lock().unwrap().get(name).map(|entry| {
            let mut record = entry.record();
            record.deleting = pending;
            (record, entry.node.clone())
        }) else {
            return Err(not_found(name));
        };
        // First, so a daemon that dies part-way finishes the delete when it
        // restarts rather than restoring the App against a partial Prefix.
        let tombstone = Record {
            deleting: true,
            ..record.clone()
        };
        // A retry already has a durable tombstone: never write a live
        // fallback over it. Both paths recheck authority after the Commit
        // lock wait, before cleanup can destroy anything.
        let marked = async {
            state::check_for(claim.as_ref(), name, managed_by.as_ref()).await?;
            if !pending {
                // An earlier tombstone write may have landed without its
                // answer. First complete any pending repair, then write a
                // tombstone without a live fallback. The pending repair may
                // also belong to a prior live change that never finished.
                if uncertain {
                    state::fence(claim.as_ref(), "the delete tombstone was repaired", async {
                        self.finish_repair(name).await
                    })
                    .await?;
                }
                let fallback = if uncertain { tombstone.clone() } else { record };
                self.write_record(&tombstone, claim.as_ref(), fallback)
                    .await?;
            }
            Ok::<(), Error>(())
        }
        .await;
        if let Err(error) = marked {
            let unrepaired = self.unrepaired.lock().unwrap().contains_key(name);
            if (unrepaired || uncertain) && !pending {
                // A tombstone may have landed. Stop the Nodes, which turn
                // new requests away while they drain, and keep the delete
                // active until they have stopped so a retry cannot overlap
                // their drain.
                if let Some(node) = &node {
                    node.stop(Shutdown::Preserve).await;
                }
            }
            if pending {
                self.schedule_cleanup(name, created, &error);
            } else if let Some(entry) = self.apps.lock().unwrap().get_mut(name) {
                entry.deletion = if unrepaired || uncertain {
                    Deletion::Uncertain
                } else {
                    Deletion::Live
                };
                if entry.deletion == Deletion::Live {
                    entry.operators.send_replace(false);
                }
            }
            self.changed.notify_one();
            self.publish_services();
            return Err(error);
        }
        // The Node goes and the Prefix with it, so there is no one to hand
        // ownership to. Its service stays advertised and keeps proxying to
        // the Node while it finishes the requests it accepted and turns new
        // ones away with a 503, and is cleared only once it has stopped, by
        // `finish_delete`.
        if let Some(node) = &node {
            node.stop(Shutdown::Preserve).await;
        }
        // A tombstone can commit just before the lease is lost, including
        // during the Node drain. Keep it delete-only for another authorized
        // DELETE rather than removing the Prefix under a stale lease.
        // Once pending, the stopped Node's service no longer drains.
        if let Err(error) = state::check_for(claim.as_ref(), name, managed_by.as_ref()).await {
            self.schedule_cleanup(name, created, &error);
            self.publish_services();
            return Err(error);
        }

        let removed = self.finish_delete(&tombstone).await;
        {
            let mut apps = self.apps.lock().unwrap();
            if let Err(error) = removed {
                // The Nodes are stopped; a retried delete finishes the job.
                drop(apps);
                self.schedule_cleanup(name, created, &error);
                self.publish_services();
                return Err(error);
            }
            apps.remove(name);
        }
        self.changed.notify_one();
        self.publish_services();
        // The App is gone either way; the answer says whether the deploy
        // that asked still held its lease.
        state::check(claim.as_ref()).await.map_err(|refused| match refused {
            Error::Conflict(why) => Error::Conflict(format!(
                "App {name} was deleted, but the delete's Stack lease was lost before it finished: {why}"
            )),
            refused => refused,
        })
    }

    /// Only a confirmed tombstone reaches here. A timer carries the original
    /// incarnation, and DELETE's Active transition arbitrates with manual
    /// retries. No timer is installed for an uncertain tombstone.
    fn schedule_cleanup(self: &Arc<Self>, name: &str, created: u64, error: &Error) {
        let (delay, report, generation, deadline) = {
            let mut apps = self.apps.lock().unwrap();
            let Some(entry) = apps.get_mut(name).filter(|entry| entry.created == created) else {
                return;
            };
            entry.deletion = Deletion::Pending;
            entry.cleanup_generation = entry.cleanup_generation.wrapping_add(1);
            entry.cleanup_failures += 1;
            entry.cleanup_error = Some(error.message());
            let reason = cleanup_log_reason(error);
            let changed = entry.cleanup_log_reason.as_deref() != Some(reason.as_str());
            entry.cleanup_log_reason = Some(reason);
            let delay = entry.retry_delay;
            entry.retry_delay = next_cleanup_delay(delay);
            let deadline = Instant::now() + delay;
            entry.next_cleanup_retry = Some(deadline);
            (
                delay,
                changed || entry.cleanup_failures.is_power_of_two(),
                entry.cleanup_generation,
                deadline,
            )
        };
        self.changed.notify_one();
        if report {
            eprintln!(
                "organismd: could not finish deleting App {name}; retrying in {delay:?}: {}",
                error.message()
            );
        }
        let supervisor = self.clone();
        let name = name.to_string();
        tokio::spawn(async move {
            tokio::select! {
                () = tokio::time::sleep_until(deadline.into()) => {}
                _ = supervisor.registry.fence().cancelled() => return,
                _ = supervisor.cleanup_stop.cancelled() => return,
            }
            if supervisor.closing.load(Ordering::SeqCst)
                || supervisor.registry.fence().is_cancelled()
                || !supervisor
                    .apps
                    .lock()
                    .unwrap()
                    .get(&name)
                    .is_some_and(|entry| {
                        entry.created == created
                            && entry.deletion == Deletion::Pending
                            && entry.cleanup_generation == generation
                    })
            {
                return;
            }
            // The incarnation is checked again inside DELETE, after any
            // asynchronous lease check; a replacement cannot be removed.
            tokio::select! {
                _ = supervisor.cleanup_stop.cancelled() => {}
                _ = supervisor.registry.fence().cancelled() => {}
                _ = supervisor.delete_incarnation(&name, None, Some(created), Some(generation)) => {}
            }
        });
    }

    /// Deletes a stopped App's data directories, Prefix, secrets, App
    /// tokens and Tailscale Service, and, last, marks its record deleted, so an interrupted delete
    /// leaves an App to delete again rather than an orphaned Prefix or
    /// secret. The record itself stays (see [`Record::deleted`]).
    async fn finish_delete(&self, tombstone: &Record) -> Result<(), Error> {
        let name = &tombstone.app.name;
        let cleared = async {
            remove_dir(&self.app_dir(name))?;
            self.bucket
                .delete_prefix(name)
                .await
                .with_context(|| format!("delete Prefix {name}"))?;
            // Under the broker's lock: a change that saw the App live has
            // landed by now, and every later one sees it deleting.
            let held = self.secrets.lock(name).await;
            self.secrets.delete(&held, name).await?;
            // The App is no longer live, so the tailnet node has stopped
            // taking its service up; only the lease holder changes it.
            if let Some(tailscale) = &self.tailscale {
                lease::guard(self.registry.fence(), tailscale.remove_service(name)).await?;
            }
            anyhow::Ok(())
        };
        cleared.await.map_err(Error::Internal)?;
        let deleted = Record {
            deleting: false,
            deleted: true,
            ..tombstone.clone()
        };
        self.write_record(&deleted, None, tombstone.clone())
            .await
            .map(|_| ())
    }

    /// Replaces the App's Brokered secrets.
    pub async fn set_secrets(
        &self,
        name: &str,
        secrets: BTreeMap<String, String>,
        claim: Option<Claim>,
    ) -> Result<(), Error> {
        secrets::validate(&secrets).map_err(Error::Invalid)?;
        if !self.secrets.configured() {
            return Err(Error::Conflict(format!(
                "the secret broker is not configured: set secrets.listen in the config and {} in organismd's environment",
                secrets::IDENTITY_ENV
            )));
        }
        let (created, managed_by) =
            self.live_entry(name, |entry| (entry.created, entry.managed_by.clone()))?;
        state::check_for(claim.as_ref(), name, managed_by.as_ref()).await?;
        let held = self.broker_lock(name).await?;
        self.live_entry(name, |entry| entry.created == created)?
            .then_some(())
            .ok_or_else(|| replaced(name))?;
        state::check_for(claim.as_ref(), name, managed_by.as_ref()).await?;
        let previous = self
            .secrets
            .snapshot(&held, name, created)
            .await
            .map_err(Error::Internal)?;
        // Checking again after the snapshot avoids sending a mutation once
        // authority has already been lost; any sent write is repaired below.
        state::check_for(claim.as_ref(), name, managed_by.as_ref()).await?;
        self.secrets
            .begin_set(&held, name, created, &previous)
            .await
            .map_err(Error::Internal)?;
        let written = state::fence(claim.as_ref(), "the secret replacement landed", async {
            self.secrets
                .set(&held, name, created, &secrets)
                .await
                .map_err(|error| match error.downcast_ref::<object_store::Error>() {
                    Some(
                        object_store::Error::Precondition { .. }
                        | object_store::Error::AlreadyExists { .. },
                    ) => Error::Conflict(format!(
                        "App {name}'s secrets changed while being written; try again"
                    )),
                    _ => Error::Internal(error),
                })
        })
        .await;
        if let Err(refused) = written {
            // The storage request may still arrive after this future was
            // dropped. Bump its ETag with fresh encrypted ciphertext *before*
            // answering 409, including when the original key was absent.
            self.secrets
                .restore(&held, name, created)
                .await
                .map_err(|failure| {
                    Error::Internal(failure.context(format!(
                        "App {name}'s refused secret replacement could not be repaired"
                    )))
                })?;
            return Err(refused);
        }
        self.secrets
            .accept_set(&held, name, created)
            .await
            .map_err(Error::Internal)?;
        Ok(())
    }

    /// Issues an App token that fetches the App's secrets.
    pub async fn issue_token(&self, name: &str) -> Result<Issued, Error> {
        let held = self.broker_lock(name).await?;
        self.live_entry(name, |_| ())?;
        self.secrets
            .issue(&held, name, false)
            .await
            .map_err(Error::Internal)
    }

    /// Revokes the App token `id`, which fetches nothing from then on.
    pub async fn revoke_token(&self, name: &str, id: &str) -> Result<(), Error> {
        let held = self.broker_lock(name).await?;
        self.live_entry(name, |_| ())?;
        match self.secrets.revoke(&held, name, id).await {
            Ok(true) => Ok(()),
            Ok(false) => Err(Error::NotFound(format!("App {name} has no App token {id}"))),
            Err(error) => Err(Error::Internal(error)),
        }
    }

    /// The App's secrets for a caller presenting `token`; `None` unless it
    /// is a valid App token of that App, and the App is live. A token of the
    /// wrong shape is refused before anything else. The token is checked and
    /// the secrets read under the App's broker lock, so both come from one
    /// incarnation of the App, and no revoke, set, or delete lands between
    /// them; the whole fetch gives up after [`FETCH_TIMEOUT`].
    pub async fn fetch_secrets(
        &self,
        name: &str,
        token: &str,
    ) -> anyhow::Result<Option<BTreeMap<String, String>>> {
        if !secrets::well_formed(token) || self.live_entry(name, |_| ()).is_err() {
            return Ok(None);
        }
        let fetch = async {
            let held = self.secrets.lock(name).await;
            let Ok(created) = self.live_entry(name, |entry| entry.created) else {
                return Ok(None);
            };
            self.secrets.fetch(&held, name, created, token).await
        };
        tokio::time::timeout(FETCH_TIMEOUT, fetch)
            .await
            .map_err(|_| {
                anyhow::anyhow!("App {name}'s secrets took longer than {FETCH_TIMEOUT:?} to read")
            })?
    }

    /// The App's broker lock, refused when the daemon brokers no secrets.
    async fn broker_lock(&self, name: &str) -> Result<secrets::Held, Error> {
        if !self.secrets.configured() {
            return Err(Error::Conflict(format!(
                "the secret broker is not configured: set secrets.listen in the config and {} in organismd's environment",
                secrets::IDENTITY_ENV
            )));
        }
        Ok(self.secrets.lock(name).await)
    }

    /// Runs `read` on the App's entry, failing when the App doesn't exist or
    /// is being deleted.
    fn live_entry<T>(&self, name: &str, read: impl FnOnce(&mut Entry) -> T) -> Result<T, Error> {
        let mut apps = self.apps.lock().unwrap();
        Ok(read(live_in_mut(&mut apps, name)?))
    }

    /// Starts a celld operator command against the App's Fleet.
    pub fn operator(&self, name: &str, args: &[String]) -> Result<Operator, Error> {
        crate::celld::check_operator_args(args).map_err(Error::Invalid)?;
        let apps = self.apps.lock().unwrap();
        // Under the lock `close` sets it with, so a command either starts
        // before a fence cancels every App's commands or not at all.
        self.refuse_while_closing()?;
        let entry = live_in(&apps, name)?;
        let child = self
            .celld
            .operator(&self.fleet_bucket(name), args)
            .map_err(Error::Internal)?;
        Ok(Operator {
            child,
            cancelled: entry.operators.subscribe(),
        })
    }

    /// Drains every Node. Apps and their Prefixes are kept.
    pub async fn shutdown(&self) {
        let nodes = self.close();
        // Each Node starts again as itself when organismd does.
        futures::future::join_all(nodes.iter().map(|node| node.stop(Shutdown::Preserve))).await;
    }

    /// Kills every Node of every App at once, with no drain, for when
    /// organismd no longer owns the bucket and must stop writing to it.
    pub async fn kill(&self) {
        let nodes = self.close();
        // Operator commands carry the bucket credentials, so they die with
        // the Nodes rather than outlive the lease.
        let operators = self.cancel_operators();
        tokio::join!(
            futures::future::join_all(nodes.iter().map(|node| node.kill())),
            futures::future::join_all(operators.iter().map(|operators| operators.closed())),
        );
    }

    /// Tells every App's operator commands to stop, and returns the senders
    /// whose `closed` resolves once each command is reaped.
    fn cancel_operators(&self) -> Vec<watch::Sender<bool>> {
        let apps = self.apps.lock().unwrap();
        apps.values()
            .map(|entry| {
                entry.operators.send_replace(true);
                entry.operators.clone()
            })
            .collect()
    }

    /// Stops organismd from starting any Node, and returns every Node.
    fn close(&self) -> Vec<Arc<Node>> {
        let apps = self.apps.lock().unwrap();
        self.closing.store(true, Ordering::SeqCst);
        self.cleanup_stop.cancel();
        apps.values()
            .flat_map(|entry| entry.nodes().cloned())
            .collect()
    }

    fn refuse_while_closing(&self) -> Result<(), Error> {
        match self.closing.load(Ordering::SeqCst) {
            true => Err(Error::Conflict("organismd is stopping".to_string())),
            false => Ok(()),
        }
    }

    fn next_created(&self) -> u64 {
        self.created.fetch_add(1, Ordering::SeqCst)
    }

    /// Refuses `app`, as it would replace any App of its name, when the
    /// Apps' limits no longer fit the host budget.
    fn check_budget(&self, apps: &BTreeMap<String, Entry>, app: &App) -> Result<(), Error> {
        let mut changed: Vec<&App> = live(apps).filter(|other| other.name != app.name).collect();
        changed.push(app);
        resources::check(&self.budget, &changed)
            .map_err(|error| Error::Conflict(format!("App {}: {error}", app.name)))
    }

    /// Restarts each Node that exits without organismd stopping it, after a
    /// backoff that follows its exit status. celld binds its public port as
    /// it starts, so a process outside organismd can take the port while the
    /// Node is down; a Node that lost its port moves to a new one at once,
    /// up to a small cap.
    fn supervise(self: &Arc<Self>, app: String, node: Arc<Node>) {
        let supervisor = Arc::downgrade(self);
        tokio::spawn(async move {
            let mut node = node;
            let mut backoff = Backoff::default();
            let mut port_restarts = 0;
            // Whether the last attempt to start a Node failed, leaving the
            // exited one in place.
            let mut spawn_failed = false;
            loop {
                node.exited().await;
                // A Node stopped by a delete or a stop exits like any other;
                // neither restarts it, so it gets no restart to announce.
                let Some(owner) = supervisor.upgrade() else {
                    return;
                };
                if !owner.holds(&owner.apps.lock().unwrap(), &app, &node) {
                    return;
                }
                drop(owner);
                let prefix = format!("[{app}/{}]", node.name);
                let delay = if !spawn_failed && node.lost_public_port() {
                    port_restarts += 1;
                    if port_restarts > PORT_COLLISION_RESTARTS {
                        let failure = node.failure().unwrap_or_default();
                        node.set_failure(format!(
                            "{failure}; gave up after {PORT_COLLISION_RESTARTS} restarts on new ports"
                        ));
                        if let Some(supervisor) = supervisor.upgrade() {
                            supervisor.changed.notify_one();
                        }
                        return;
                    }
                    std::time::Duration::ZERO
                } else {
                    port_restarts = 0;
                    let delay = if spawn_failed {
                        backoff.delay(None, Duration::ZERO)
                    } else {
                        backoff.delay(node.exit_code(), node.started.elapsed())
                    };
                    log_line(
                        true,
                        &prefix,
                        &format!("organism: restarting in {}s", delay.as_secs_f32()),
                    );
                    node.set_restart(Some(delay));
                    if let Some(supervisor) = supervisor.upgrade() {
                        supervisor.changed.notify_one();
                    }
                    delay
                };
                tokio::time::sleep(delay).await;

                let Some(supervisor) = supervisor.upgrade() else {
                    return;
                };
                let mut apps = supervisor.apps.lock().unwrap();
                if !supervisor.holds(&apps, &app, &node) {
                    return;
                }
                // The Node starts again as itself, on its own port unless
                // celld lost it or something else holds it now.
                let keep = (!node.lost_public_port()).then(|| node.public.port());
                let config = &apps[&app].app;
                match supervisor.spawn_node(&apps, config, node.generation, node.restarts + 1, keep)
                {
                    Ok(replacement) => {
                        let message = match port_restarts {
                            0 if replacement.public == node.public => {
                                format!("organism: restarted ({})", replacement.restarts)
                            }
                            0 => format!(
                                "organism: restarted ({}) on public port {}, since {} was taken",
                                replacement.restarts, replacement.public, node.public
                            ),
                            restart => format!(
                                "organism: restarted on public port {} ({restart}/{PORT_COLLISION_RESTARTS})",
                                replacement.public
                            ),
                        };
                        log_line(false, &prefix, &message);
                        let replacement = Arc::new(replacement);
                        let moved = replacement.public != node.public;
                        apps.get_mut(&app).expect("checked above").node = Some(replacement.clone());
                        if moved {
                            supervisor.record_port(&app);
                        }
                        node = replacement;
                        spawn_failed = false;
                        supervisor.changed.notify_one();
                    }
                    Err(error) => {
                        // Retried with the backoff, like a crash.
                        let failure = format!("restart failed: {error:#}");
                        log_line(true, &prefix, &format!("organism: {failure}"));
                        node.set_restart(None);
                        node.set_failure(failure);
                        spawn_failed = true;
                        supervisor.changed.notify_one();
                    }
                }
            }
        });
    }

    /// Whether supervision still owns `node`: the live App's Node, with
    /// organismd not stopping. Deleting, stopping, or changing the App owns
    /// it otherwise; a Node started then would escape them.
    fn holds(&self, apps: &BTreeMap<String, Entry>, app: &str, node: &Arc<Node>) -> bool {
        !self.closing.load(Ordering::SeqCst)
            && !node.retired()
            && apps
                .get(app)
                .filter(|entry| entry.deletion == Deletion::Live)
                .and_then(|entry| entry.node.as_ref())
                .is_some_and(|held| Arc::ptr_eq(held, node))
    }

    /// The App's Fleet as celld names it: `<bucket>/<prefix>`.
    fn fleet_bucket(&self, app: &str) -> String {
        format!("{}/{app}", self.bucket_name)
    }

    fn app_dir(&self, app: &str) -> PathBuf {
        self.data_dir.join("apps").join(app)
    }

    /// Deletes the data directories of every generation of the App's Node
    /// but `generation`: what a daemon that died mid-Roll left behind, either
    /// the Roll's Node or, once the Registry named it, the one it replaced.
    fn prune_generations(&self, app: &str, generation: u64) {
        let nodes = self.app_dir(app).join("nodes");
        let Ok(entries) = std::fs::read_dir(&nodes) else {
            return;
        };
        let keep = generation.to_string();
        for entry in entries.flatten() {
            if entry.file_name() == keep.as_str() {
                continue;
            }
            if let Err(error) = remove_dir(&entry.path()) {
                log_line(
                    true,
                    &format!("[{app}]"),
                    &format!("organism: could not delete an old Node's data: {error:#}"),
                );
            }
        }
    }

    /// The data directory of the App's Node at `generation`.
    fn node_dir(&self, app: &str, generation: u64) -> PathBuf {
        self.app_dir(app).join("nodes").join(generation.to_string())
    }

    /// Starts a Node of the tracked App `app` at `generation`, with that
    /// config, the App's or a Roll's, and its share of the host. A Node that
    /// starts again as itself passes the public port it held in `keep`, and
    /// keeps it unless something else took it meanwhile.
    fn spawn_node(
        &self,
        apps: &BTreeMap<String, Entry>,
        app: &App,
        generation: u64,
        restarts: u32,
        keep: Option<u16>,
    ) -> anyhow::Result<Node> {
        let node = generation.to_string();
        let mut ports = allocated_ports(apps);
        if let Some(port) = keep {
            ports.remove(&port);
        }
        let public = self.pick_public_port(&ports, keep)?;
        ports.insert(public.port());
        let internal = free_loopback_port(&ports)?;
        let mut node = self.celld.spawn(NodeSpec {
            app: app.name.clone(),
            // Stable across restarts, so celld can reload cleanly, and unique
            // across Apps sharing the host.
            id: format!("{}.{node}", app.name),
            generation,
            bucket: self.fleet_bucket(&app.name),
            public,
            internal,
            data_dir: self.node_dir(&app.name, generation),
            env: self.node_env(apps, app)?,
            name: node,
        })?;
        node.restarts = restarts;
        Ok(node)
    }

    /// A public port for a Node from `celld.portRange`: `keep` while it is
    /// in the range, no other Node holds it and nothing else is bound to it,
    /// else the next free port after it, or after a random one for a Node
    /// with no port to keep, so daemons sharing a host rarely pick alike.
    fn pick_public_port(
        &self,
        allocated: &HashSet<u16>,
        keep: Option<u16>,
    ) -> anyhow::Result<SocketAddr> {
        let range = self.port_range;
        if let Some(public) = keep
            .filter(|port| range.contains(*port))
            .and_then(|port| free_port(port, allocated))
        {
            return Ok(public);
        }
        let start = match keep {
            Some(port) => port.wrapping_add(1),
            None => {
                let mut bytes = [0; 2];
                getrandom::getrandom(&mut bytes).context("read random bytes")?;
                let span = u32::from(range.last - range.first) + 1;
                let offset = u32::from(u16::from_ne_bytes(bytes)) % span;
                range.first + offset as u16
            }
        };
        range
            .starting_at(start)
            .filter(|port| Some(*port) != keep)
            .find_map(|port| free_port(port, allocated))
            .ok_or_else(|| PortsExhausted(range).into())
    }

    /// The environment a Node of `app` starts with: the App's own, its share
    /// of the host, and its OTEL service name unless the App names one.
    fn node_env(
        &self,
        apps: &BTreeMap<String, Entry>,
        app: &App,
    ) -> anyhow::Result<Vec<(String, String)>> {
        // `app` stands in for the App's recorded config, as a Roll's does.
        let live: Vec<&App> = live(apps)
            .map(|other| if other.name == app.name { app } else { other })
            .collect();
        let share = resources::of(&self.budget, &live, app).map_err(anyhow::Error::msg)?;
        let mut env = app.env.clone();
        env.entry("OTEL_SERVICE_NAME".to_string())
            .or_insert_with(|| app.name.clone());
        env.insert("CELLD_MAX_RSS_MB".to_string(), share.memory_mb.to_string());
        env.insert(
            "CELLD_PLACEMENT_WEIGHT".to_string(),
            share.placement_weight.to_string(),
        );
        Ok(env.into_iter().collect())
    }
}

impl Error {
    pub fn message(&self) -> String {
        match self {
            Self::Invalid(message) | Self::NotFound(message) | Self::Conflict(message) => {
                message.clone()
            }
            Self::Internal(error) => format!("{error:#}"),
        }
    }
}

/// Every App whose Nodes count against the host budget.
fn live(apps: &BTreeMap<String, Entry>) -> impl Iterator<Item = &App> {
    apps.values()
        .filter(|entry| entry.deletion == Deletion::Live)
        .map(|entry| &entry.app)
}

/// Refuses a name an App, even one still being deleted, already holds.
/// The refusal for a request whose App was deleted and created again under
/// its name while the request waited.
fn delete_target(apps: &BTreeMap<String, Entry>, name: &str) -> Result<u64, Error> {
    apps.get(name)
        .map(|entry| entry.created)
        .ok_or_else(|| not_found(name))
}

fn check_delete_target(name: &str, expected: u64, current: u64) -> Result<(), Error> {
    if expected != current {
        return Err(replaced(name));
    }
    Ok(())
}

fn not_found(name: &str) -> Error {
    Error::NotFound(format!("App {name} does not exist"))
}

/// The App's entry, refused when the App doesn't exist or is being deleted.
fn live_in<'a>(apps: &'a BTreeMap<String, Entry>, name: &str) -> Result<&'a Entry, Error> {
    let entry = apps.get(name).ok_or_else(|| not_found(name))?;
    if entry.deletion != Deletion::Live {
        return Err(Error::Conflict(format!("App {name} is being deleted")));
    }
    Ok(entry)
}

/// [`live_in`], for changing the entry.
fn live_in_mut<'a>(
    apps: &'a mut BTreeMap<String, Entry>,
    name: &str,
) -> Result<&'a mut Entry, Error> {
    live_in(apps, name)?;
    Ok(apps.get_mut(name).expect("live"))
}

fn replaced(name: &str) -> Error {
    Error::Conflict(format!(
        "App {name} was deleted and created again while this request waited"
    ))
}

fn conflict(apps: &BTreeMap<String, Entry>, name: &str) -> Result<(), Error> {
    match apps.get(name) {
        None => Ok(()),
        Some(existing) if existing.deletion != Deletion::Live => Err(Error::Conflict(format!(
            "App {name} is still being deleted"
        ))),
        Some(_) => Err(Error::Conflict(format!("App {name} already exists"))),
    }
}

impl Entry {
    fn new(record: Record) -> Self {
        Self {
            app: record.app,
            managed_by: record.managed_by,
            node: None,
            roll: None,
            start_error: None,
            deletion: if record.deleting {
                Deletion::Pending
            } else {
                Deletion::Live
            },
            created: record.created,
            generation: record.generation,
            port: record.port,
            version: record.version,
            artifact: record.artifact,
            stored: record.stored,
            commit: Arc::default(),
            operators: watch::Sender::new(false),
            retry_delay: CLEANUP_FIRST_DELAY,
            cleanup_failures: 0,
            cleanup_error: None,
            cleanup_log_reason: None,
            next_cleanup_retry: None,
            cleanup_generation: 0,
        }
    }

    /// The public port of the App's Node: the running Node's, or else the
    /// one its Registry record names.
    fn public_port(&self) -> u16 {
        (self.node.as_ref()).map_or(self.port, |node| node.public.port())
    }

    /// The App's Node, then the new one while a Roll runs.
    fn nodes(&self) -> impl Iterator<Item = &Arc<Node>> {
        let rolling = (self.roll.as_ref()).and_then(|roll| roll.node.as_ref());
        self.node.iter().chain(rolling)
    }

    /// The App's Registry record.
    fn record(&self) -> Record {
        Record {
            app: self.app.clone(),
            managed_by: self.managed_by.clone(),
            version: self.version.clone(),
            artifact: self.artifact.clone(),
            created: self.created,
            generation: self.generation,
            port: self.public_port(),
            deleting: self.deletion != Deletion::Live,
            deleted: false,
            nonce: String::new(),
            stored: None,
        }
    }

    fn view(&self) -> AppView {
        let (next_cleanup_retry, cleanup_retry_remaining_ms) = self
            .next_cleanup_retry
            .map(|at| {
                let (deadline, remaining) =
                    cleanup_retry_times(at, Instant::now(), SystemTime::now());
                (deadline, Some(remaining))
            })
            .unwrap_or((None, None));
        AppView {
            name: self.app.name.clone(),
            owner: self.app.owner.clone(),
            managed_by: self.managed_by.clone(),
            memory_mb: self.app.memory_mb,
            placement_weight: self.app.placement_weight,
            env: self.app.env.clone(),
            tailscale: self.app.tailscale.as_ref().map(|tailscale| AppServiceView {
                tags: Some(tailscale.tags.clone()),
                service: None,
            }),
            deleting: self.deletion != Deletion::Live,
            cleanup_error: self.cleanup_error.clone(),
            next_cleanup_retry,
            cleanup_retry_remaining_ms,
            start_error: self.start_error.clone(),
            version: self.version.clone(),
            artifact: self.artifact.clone(),
            port: self.public_port(),
            nodes: self
                .nodes()
                .map(|node| NodeView {
                    name: node.name.clone(),
                    id: node.id.clone(),
                    generation: node.generation,
                    pid: node.pid,
                    public_port: node.public.port(),
                    internal_port: node.internal().map(|address| address.port()),
                    running: node.running(),
                    healthy: node.healthy(),
                    exit_code: node.exit_code(),
                    error: node.failure(),
                    restarts: node.restarts,
                    memory_mb: node_setting(node, "CELLD_MAX_RSS_MB"),
                    placement_weight: node_setting(node, "CELLD_PLACEMENT_WEIGHT"),
                    uptime_seconds: node.running().then(|| node.started.elapsed().as_secs()),
                    backoff: node.restart().map(|(at, delay)| BackoffView {
                        delay_ms: delay.as_millis() as u64,
                        remaining_ms: at.saturating_duration_since(Instant::now()).as_millis()
                            as u64,
                    }),
                    celld: None,
                })
                .collect(),
            roll: self.roll.as_ref().map(|roll| RollView {
                state: match roll.node {
                    Some(_) => RollState::Rolling,
                    None => RollState::Failed,
                },
                generation: roll.generation,
                overcommit_mb: (roll.node.as_ref())
                    .and(self.node.as_ref())
                    .filter(|node| node.running())
                    .and_then(|node| node_setting(node, "CELLD_MAX_RSS_MB")),
                error: roll.error.clone(),
            }),
        }
    }
}

fn node_setting(node: &Node, key: &str) -> Option<u64> {
    node.env
        .iter()
        .find(|(name, _)| name == key)
        .and_then(|(_, value)| value.parse().ok())
}

/// Every port a Node holds, including the Nodes of an App being deleted,
/// until its entry is gone, and the public port each live App's Registry
/// record names, so a Node not started yet, during a restore or while its
/// start is retried, keeps its port.
fn allocated_ports(apps: &BTreeMap<String, Entry>) -> HashSet<u16> {
    apps.values()
        .flat_map(|entry| {
            let recorded = (entry.deletion == Deletion::Live).then_some(entry.port);
            entry
                .nodes()
                .flat_map(|node| [node.public.port(), node.operator_port()])
                .chain(recorded)
        })
        .collect()
}

/// `celld.portRange` has no port left for a Node.
#[derive(Debug)]
struct PortsExhausted(PortRange);

impl std::fmt::Display for PortsExhausted {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "celld.portRange {} has no free port: other Nodes hold or other processes bind every one",
            self.0
        )
    }
}

impl std::error::Error for PortsExhausted {}

/// A Node of App `name` that could not start: a conflict when the port
/// range is exhausted, which the operator resolves, else an internal error.
fn start_failed(name: &str, error: anyhow::Error) -> Error {
    match error.downcast_ref::<PortsExhausted>() {
        Some(exhausted) => Error::Conflict(format!("App {name}: {exhausted}")),
        None => Error::Internal(error),
    }
}

/// How many ports the kernel may offer that another Node already holds.
const PORT_ATTEMPTS: usize = 64;

/// A loopback port from the kernel's ephemeral range, for a Node's operator
/// listener, that is free now and not allocated to any Node listener. Only
/// public ports come from `celld.portRange`: an operator port lasts only as
/// long as its Node process. organismd picks ports before celld binds them,
/// so it must not hand the same port out twice meanwhile. A process outside
/// organismd can still take a port first; supervision handles the Node's
/// bind failure.
fn free_loopback_port(allocated: &HashSet<u16>) -> anyhow::Result<SocketAddr> {
    for _ in 0..PORT_ATTEMPTS {
        let listener =
            TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).context("pick a loopback port")?;
        let address = listener.local_addr()?;
        if !allocated.contains(&address.port()) {
            return Ok(address);
        }
    }
    anyhow::bail!("found no free loopback port after {PORT_ATTEMPTS} attempts")
}

/// The loopback `port` if no Node holds it and nothing else is bound to it
/// now.
fn free_port(port: u16, allocated: &HashSet<u16>) -> Option<SocketAddr> {
    if allocated.contains(&port) {
        return None;
    }
    let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, port)).ok()?;
    listener.local_addr().ok()
}

fn remove_dir(dir: &std::path::Path) -> anyhow::Result<()> {
    match std::fs::remove_dir_all(dir) {
        Err(error) if error.kind() != std::io::ErrorKind::NotFound => {
            Err(error).with_context(|| format!("remove {}", dir.display()))
        }
        _ => Ok(()),
    }
}
