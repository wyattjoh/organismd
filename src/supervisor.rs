//! Keeps each App's Nodes running and tears them down with the App.

mod assets;
pub(crate) mod backoff;
mod change;
mod commit;
mod containers;
mod events;
mod exposure;
pub use commit::{CommitSecrets, CommitWorker, WorkerView};
mod resources;
mod status;
mod workerd_instance;

use std::collections::{BTreeMap, HashSet};
use std::net::{Ipv4Addr, SocketAddr, TcpListener};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use anyhow::{Context, bail};
use object_store::UpdateVersion;
use serde::Serialize;
use tokio::process::Child;
use tokio::sync::watch;
use tokio_util::sync::CancellationToken;

use crate::access::{self, Scope};
use crate::app::{App, ManagedBy};
use crate::bucket::Bucket;
use crate::celld::{self, Celld, Node, NodeSpec, Shutdown};
use crate::config::{BLOCK_PORTS, Budget, PortRange, SandboxMode};
use crate::lease;
use crate::log::{AppLogs, log_line};
use crate::public::{Public, Route};
use crate::registry::{Deployed, Record, Registry};
use crate::sandbox::{BaseRuleset, Sandbox, SandboxView};
use crate::secrets::{self, Broker, Issued};
use crate::state::{self, Claim};
use crate::tailscale::{AppService, Tailscaled};
use backoff::Backoff;
use workerd_instance::WorkerdInstance;

/// How long a Worker's secrets fetch may take, waiting for its App's broker
/// lock included, so a slow bucket fails it rather than holding it open.
const FETCH_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(5);

/// How often organismd tries to rewrite an App's Registry record after a
/// write to it failed or was abandoned.
const REPAIR_ATTEMPTS: usize = 3;

/// How often every running Node's health is checked for status.
const HEALTH_INTERVAL: Duration = Duration::from_secs(1);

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

/// How often a Node whose public port was taken is moved to a new one before
/// organismd gives up on it.
const PORT_COLLISION_RESTARTS: u32 = 3;

pub enum Error {
    Invalid(String),
    /// An authenticated API token whose role or Scope doesn't reach what it
    /// asked for (ADR 0016).
    Forbidden(String),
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
    /// Where every App's block of ports comes from.
    port_range: PortRange,
    /// Ports no App's block may hold.
    reserved: Vec<u16>,
    /// How long a Roll waits for the App's new Node to serve.
    roll_timeout: Duration,
    /// celld's epoch GC grace for every Node whose App's `env` sets none.
    ltx_retention_seconds: Option<u64>,
    /// celld's idle eviction, resident-cell cap and request body limit for
    /// every Node whose App's `env` sets none of its own.
    node_limits: Vec<(&'static str, String)>,
    registry: Registry,
    /// Each App's Brokered secrets and App tokens.
    secrets: Arc<Broker>,
    apps: Mutex<BTreeMap<String, Entry>>,
    events: watch::Sender<Option<Arc<str>>>,
    events_started: AtomicBool,
    changed: Arc<tokio::sync::Notify>,
    /// Serializes ingress snapshots with their send, so an older snapshot
    /// cannot republish a port after the child's exit withdrew it.
    publishing: Mutex<()>,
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
    /// Each workerd launch/Commit and child holds a receiver until finished.
    /// Admission and close both take the apps lock.
    workerd_tasks: watch::Sender<()>,
    /// Numbers each App incarnation as it is created, so work begun for a
    /// deleted App never applies to one created again under its name.
    created: AtomicU64,
    /// organismd's tailnet node, when it runs one.
    tailscale: Option<Arc<Tailscaled>>,
    /// Confines every Node; `None` with `sandbox.mode` `none`.
    sandbox: Option<Sandbox>,
    sandbox_view: SandboxView,
    /// The config's `public` section, when Apps may have public hostnames.
    public: Option<Arc<Public>>,
    /// The State reseal pass and its rotation report, for status.
    reseal: Option<Arc<crate::state::Reseal>>,
    /// `celld diagnose`'s verdict on the store at startup, for status.
    store_diagnosis: Mutex<Option<crate::celld::StoreDiagnosis>>,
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
    /// Runtime explicitly stamped on create; absent Registry values are legacy.
    runtime: Option<crate::registry::Runtime>,
    /// The stack and stage that manage the App, if a create or a takeover
    /// named them.
    managed_by: Option<ManagedBy>,
    /// Whom the App's last takeover took it from.
    previous_owner: Option<String>,
    /// Durable Object namespace identity assigned by the App Config producer.
    class_keys: crate::app_config::ClassKeys,
    /// The App's one Node, once started.
    node: Option<Arc<Node>>,
    /// A published workerd Instance, never used as a celld Node.
    workerd: Option<Arc<WorkerdInstance>>,
    /// Reserved from unpublished slot selection through publication or reap.
    workerd_pending_port: Option<u16>,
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
    /// How that Commit deployed it; see [`Record::deployed`].
    deployed: Option<Deployed>,
    /// See [`Record::committing`].
    committing: Option<String>,
    access_commit_pending: bool,
    /// How a Commit under way exposes the App once it deploys; see
    /// [`Self::exposure`].
    exposing: Option<exposure::Exposure>,
    /// `true` while no Node of the App may start: a Commit is between its
    /// first and last deploy, or one cut short is not yet rolled back, so
    /// the Fleet's selector may name a member the App doesn't serve, which
    /// a starting Node would serve. Read and set under the `apps` lock;
    /// waiters subscribe to learn when it clears.
    held: watch::Sender<bool>,
    /// Why rolling back the App's cut-short Commit failed; retried with the
    /// cleanup backoff while its Node starts stay held.
    rollback_error: Option<String>,
    /// Why the D1 migrations of the App's first Commit failed, which has
    /// no earlier Commit to roll back to; see [`Record::migration_error`].
    migration_error: Option<String>,
    /// See [`Record::rolling_back`]; cleared with `committing`.
    rolling_back: bool,
    /// How often rolling back has failed since the hold began, and the root
    /// cause last logged, so a retry logs only a changed cause or on
    /// power-of-two attempts, as cleanup does.
    rollback_failures: u64,
    rollback_log_reason: Option<String>,
    /// Invalidates a sleeping rollback retry once the selector names the
    /// Worker the App serves again.
    rollback_generation: u64,
    /// The version of the App's Registry record as organismd last wrote it,
    /// which its next write must still find; `None` when unknown, such as
    /// after a restore or a failed write.
    stored: Option<UpdateVersion>,
    /// Held for the whole of a Commit or a change to the App's Nodes, so
    /// none of them overlap.
    commit: Arc<tokio::sync::Mutex<()>>,
    /// The App's recent Node output, across its Nodes; closed when the
    /// entry goes, so followers' streams end with the App.
    logs: Arc<AppLogs>,
    /// Tells the App's running operator commands to stop; each holds a
    /// receiver until its process is reaped.
    operators: watch::Sender<bool>,
    /// How long the next cleanup retry waits. Only the Registry tombstone
    /// grants authority to retry cleanup.
    retry: Backoff,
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
    /// Whom the App's last takeover took it from.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub previous_owner: Option<String>,
    /// The stack and stage whose Stack lease a leased change must present.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub managed_by: Option<ManagedBy>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub memory_mb: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub placement_weight: Option<u64>,
    pub env: BTreeMap<String, String>,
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
    /// Why rolling back a Commit cut short between its first and last
    /// deploy failed; the App's Node starts are held while it is retried.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub rollback_error: Option<String>,
    /// Why the D1 migrations of the App's first Commit failed, which kept
    /// its new Version; cleared by the next Commit that succeeds.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub migration_error: Option<String>,
    /// The Version of the App's last Commit.
    pub version: Option<String>,
    /// The Artifact that Commit deployed; `null` when the Version was
    /// adopted from celld, so organismd can't say.
    pub artifact: Option<String>,
    /// Every Worker of the App's last Commit, in deploy order, without
    /// configs; empty when nothing is recorded, as for an adopted Version.
    pub workers: Vec<WorkerView>,
    /// The script of the Worker serving the Hosts naming no Worker, when
    /// the App's last Commit was one of `workers`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub default_script: Option<String>,
    /// The public port of the App's Node, which its Tailscale Service
    /// proxies to on loopback and an external ingress follows.
    pub port: u16,
    /// The App's Node, and during a Roll the new one starting beside it.
    pub nodes: Vec<NodeView>,
    /// A Roll in progress, or the last one, should it have failed.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub roll: Option<RollView>,
    /// Where the App's storage credentials stand; never the credentials.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub storage_credentials: Option<crate::storage::CredentialView>,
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
    /// Whether the Node runs in its own Landlock domain.
    pub sandboxed: bool,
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
            reserved: Vec::new(),
            roll_timeout: Duration::from_secs(120),
            ltx_retention_seconds: None,
            node_limits: Vec::new(),
            registry,
            secrets,
            apps: Mutex::new(BTreeMap::new()),
            events: watch::channel(None).0,
            events_started: AtomicBool::new(false),
            changed: Arc::new(tokio::sync::Notify::new()),
            changing: tokio::sync::Mutex::new(()),
            unrepaired: Mutex::default(),
            closing: AtomicBool::new(false),
            workerd_tasks: watch::Sender::new(()),
            publishing: Mutex::new(()),
            cleanup_stop: CancellationToken::new(),
            created: AtomicU64::new(0),
            tailscale: None,
            sandbox: None,
            sandbox_view: SandboxView {
                mode: SandboxMode::None,
                abi: None,
            },
            public: None,
            reseal: None,
            store_diagnosis: Mutex::new(None),
        }
    }

    /// Picks every App's block of ports from `range`.
    pub fn with_port_range(mut self, range: PortRange) -> Self {
        self.port_range = range;
        self
    }

    /// Never gives an App a block holding one of `ports`, organismd's own
    /// listeners and its loopback storage endpoint.
    pub fn with_reserved_ports(mut self, ports: Vec<u16>) -> Self {
        self.reserved = ports;
        self
    }

    /// Gives a Roll's new Node `timeout` to serve.
    pub fn with_roll_timeout(mut self, timeout: Duration) -> Self {
        self.roll_timeout = timeout;
        self
    }

    /// Gives every Node whose App's `env` sets no `CELLD_LTX_RETENTION_SECS`
    /// that many `seconds` of epoch GC grace; `None` leaves epoch GC off.
    pub fn with_ltx_retention(mut self, seconds: Option<u64>) -> Self {
        self.ltx_retention_seconds = seconds;
        self
    }

    /// Gives every Node each of celld's variables in `limits` (idle eviction,
    /// resident-cell cap, request body limit) its App's `env` doesn't set.
    pub fn with_node_limits(mut self, limits: Vec<(&'static str, String)>) -> Self {
        self.node_limits = limits;
        self
    }

    /// Reports `id` as the Organism's id.
    pub fn with_organism_id(mut self, id: String) -> Self {
        self.organism_id = id;
        self
    }

    /// Confines every Node in its own Landlock domain, and reports `view`
    /// in status.
    pub fn with_sandbox(mut self, sandbox: Option<Sandbox>, view: SandboxView) -> Self {
        self.sandbox = sandbox;
        self.sandbox_view = view;
        self
    }

    /// What a Node of App `app` (incarnation `created`) about to start
    /// needs that takes time, so it's had before the `apps` lock is taken:
    /// the App's storage credentials, issued, proved and stored unless they
    /// were already, and a fresh
    /// base ruleset, which takes tens of thousands of syscalls (`None` when
    /// Nodes run unconfined).
    async fn node_base(&self, app: &str, created: u64) -> anyhow::Result<Option<BaseRuleset>> {
        self.celld.credentials().ensure(app, created).await?;
        match &self.sandbox {
            Some(sandbox) => sandbox.prepare().await.map(Some),
            None => Ok(None),
        }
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

    /// Lets Apps ask for a public hostname under the endpoint's domains,
    /// and routes each to its Node through it.
    /// Reports the State reseal pass and its rotation report in status.
    pub fn with_state_reseal(mut self, reseal: Arc<crate::state::Reseal>) -> Self {
        self.reseal = Some(reseal);
        self
    }

    /// Runs `celld diagnose` once against the store with organismd's own
    /// `credentials`, logs a failure as a warning, and keeps the verdict
    /// for status. A failing store never refuses the start.
    pub async fn diagnose_store(&self, credentials: &crate::config::Credentials) {
        let diagnosis = self
            .celld
            .diagnose_store(&self.bucket_name, credentials)
            .await;
        if let Some(error) = &diagnosis.error {
            eprintln!(
                "organismd: warning: celld diagnose failed on the store, starting anyway: {error}"
            );
        }
        *self.store_diagnosis.lock().unwrap() = Some(diagnosis);
    }

    pub fn with_public(mut self, public: Option<Arc<Public>>) -> Self {
        if let Some(public) = &public {
            public.notify(self.changed.clone());
        }
        self.public = public;
        self
    }

    /// `view` with where each Worker's own Tailscale Service stands, while
    /// the App is live on a tailnet node. Called without the `apps` lock
    /// held.
    fn with_service(&self, mut view: AppView) -> AppView {
        let tailscale = self.tailscale.as_ref().filter(|_| !view.deleting);
        if let Some(tailscale) = tailscale {
            for worker in &mut view.workers {
                if let Some(service) = &mut worker.service {
                    service.service = Some(tailscale.service(&worker.script));
                }
            }
        }
        view.storage_credentials = Some(self.celld.credentials().app_view(&view.name));
        view
    }

    /// Records the App and reserves a port block without starting a child.
    /// Refused when its limits don't fit the host budget. A create that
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
        // The App's block of ports is picked before the record is written,
        // so the record names it, by its first Node's public port, from the
        // start.
        let port = {
            let apps = self.apps.lock().unwrap();
            conflict(&apps, &app.name)?;
            service_conflict(&apps, &app)?;
            self.check_budget(&apps, &app)?;
            self.new_block(&apps, &app.name)
                .map_err(|error| start_failed(&app.name, error))?
        };
        let name = app.name.clone();
        let record = Record {
            app,
            runtime: Some(crate::registry::Runtime::Workerd),
            managed_by: claim.as_ref().map(|claim| claim.managed_by.clone()),
            previous_owner: None,
            class_keys: crate::app_config::ClassKeys::default(),
            version: None,
            artifact: None,
            deployed: None,
            committing: None,
            access_commit_pending: false,
            migration_error: None,
            rolling_back: false,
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
        // Creating an App is record-only. No runtime credentials, listener,
        // process or exposure exists until its first valid Commit.
        let stored = match self.write_record(&record, claim.as_ref(), fallback).await {
            Ok(stored) => stored,
            Err(error) => {
                self.revoke_unused(&name).await;
                return Err(error);
            }
        };
        let mut entry = Entry::new(record.clone());
        entry.stored = Some(stored);
        let view = self.with_service(entry.view());
        self.apps.lock().unwrap().insert(name, entry);
        self.changed.notify_one();
        Ok(view)
    }

    /// Revokes the storage credentials issued for a create that failed;
    /// should that fail too, the App's next create or delete replaces or
    /// revokes them.
    async fn revoke_unused(&self, name: &str) {
        if let Err(error) = self.celld.credentials().revoke(name).await {
            eprintln!("organismd: App {name} failed to start, and {error:#}");
        }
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
        // behind what the App serves; the served Deployment wins. One cut
        // short between its first and last deploy left the selector on a
        // member the App doesn't serve instead, so its App's Node starts
        // only once it is rolled back.
        let mut cut_short = HashSet::new();
        for record in records.iter_mut().filter(|record| {
            !record.deleting && record.runtime == Some(crate::registry::Runtime::Celld)
        }) {
            if self.adopt_served_version(record).await {
                cut_short.insert(record.app.name.clone());
            }
        }
        // Every live App is tracked before any Node starts, so each Node's
        // share of the host counts every App.
        {
            let mut apps = self.apps.lock().unwrap();
            for record in &records {
                let entry = Entry::new(record.clone());
                if cut_short.contains(&record.app.name) {
                    entry.held.send_replace(true);
                }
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
            // Never guess that a legacy celld record was migrated, and never
            // start a workerd record through celld. The explicit migration and
            // native Instance restorer are separate lifecycle capabilities.
            if record.runtime.is_none() {
                let error = format!(
                    "App {name} is a legacy Registry record and requires the explicit INFRA-459 migration"
                );
                eprintln!("organismd: {error}; not starting it");
                if let Some(entry) = self.apps.lock().unwrap().get_mut(&name) {
                    entry.start_error = Some(error);
                }
                continue;
            }
            if record.runtime == Some(crate::registry::Runtime::Workerd) {
                let error = format!("App {name} workerd restore is not yet available");
                eprintln!("organismd: {error}; not starting it");
                if let Some(entry) = self.apps.lock().unwrap().get_mut(&name) {
                    entry.start_error = Some(error);
                }
                continue;
            }
            // An App created before `shared` was switched off moves onto
            // credentials of its own as its Node starts, one App at a time.
            if let Some(error) = (self.celld.credentials())
                .migrate(&name, record.created)
                .await
            {
                eprintln!(
                    "organismd: App {name} stays on organismd's own storage credentials: {error:#}"
                );
            }
            let base = self.node_base(&name, record.created).await;
            let mut apps = self.apps.lock().unwrap();
            if self.closing.load(Ordering::SeqCst) {
                return;
            }
            if cut_short.contains(&name) {
                let why = match (record.access_commit_pending, record.rolling_back) {
                    (true, _) => {
                        format!("App {name}'s Worker Access Commit was not fully recorded")
                    }
                    (false, true) => {
                        format!("App {name} was rolling back after a Commit's D1 migrations failed")
                    }
                    (false, false) => format!(
                        "App {name}'s last Commit could not be verified against its selector"
                    ),
                };
                eprintln!("organismd: {why}; rolling it back before its Node starts");
                self.schedule_rollback(&mut apps, &name, true);
                continue;
            }
            // Retried like a Node that failed to restart.
            if !self.restore_node(&mut apps, &name, base) {
                self.retry_start(name.clone(), apps[&name].created);
            }
        }
        self.publish_services();
    }

    /// Starts the Nodes of the App its record names and tracks them. A
    /// `fresh` App starts from nothing; a restored one keeps its Nodes' data
    /// directories.
    #[allow(
        dead_code,
        reason = "legacy celld start path stays fenced until explicit migration"
    )]
    fn start(
        self: &Arc<Self>,
        record: Record,
        fresh: bool,
        base: Option<BaseRuleset>,
    ) -> Result<AppView, Error> {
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
        match self.start_node(&mut apps, &name, Ok(base)) {
            Ok(()) => Ok(apps[&name].view()),
            Err(error) => {
                apps.remove(&name);
                Err(error)
            }
        }
    }

    /// Starts the Node of an App tracked without one, confined by `base`
    /// ([`Self::node_base`]).
    fn start_node(
        self: &Arc<Self>,
        apps: &mut BTreeMap<String, Entry>,
        name: &str,
        base: anyhow::Result<Option<BaseRuleset>>,
    ) -> Result<(), Error> {
        let entry = &apps[name];
        let port = entry.port;
        let node = Arc::new(
            base.and_then(|base| {
                self.spawn_node(
                    apps,
                    &entry.app,
                    entry.generation,
                    0,
                    Placement::Keep(port),
                    base,
                )
            })
            .map_err(|error| start_failed(name, error))?,
        );
        let entry = apps.get_mut(name).expect("tracked");
        entry.node = Some(node.clone());
        entry.start_error = None;
        if node.public.port() != port {
            log_line(
                false,
                &format!("[{name}/{}]", node.name),
                &format!(
                    "organism: started on public port {}, since {port} was taken",
                    node.public
                ),
            );
            self.record_port(name);
        }
        self.supervise(name.to_string(), node);
        Ok(())
    }

    /// Starts the Node of the restored App `name`, reporting either way. One
    /// that fails stays tracked without a Node, with the error in status;
    /// returns whether it started.
    fn restore_node(
        self: &Arc<Self>,
        apps: &mut BTreeMap<String, Entry>,
        name: &str,
        base: anyhow::Result<Option<BaseRuleset>>,
    ) -> bool {
        let Err(error) = self.start_node(apps, name, base) else {
            println!("organismd: restored App {name}");
            return true;
        };
        let message = error.message();
        eprintln!("organismd: could not restore App {name}: {message}");
        apps.get_mut(name).expect("tracked").start_error = Some(message);
        self.changed.notify_one();
        false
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
                let base = supervisor.node_base(&name, created).await;
                let mut apps = supervisor.apps.lock().unwrap();
                if supervisor.closing.load(Ordering::SeqCst) {
                    return;
                }
                // A held start is left to the release of the hold.
                let waiting = apps.get(&name).is_some_and(|entry| {
                    entry.created == created
                        && entry.deletion == Deletion::Live
                        && entry.node.is_none()
                        && held_starts(entry).is_none()
                });
                if !waiting {
                    return;
                }
                if supervisor.restore_node(&mut apps, &name, base) {
                    drop(apps);
                    supervisor.changed.notify_one();
                    supervisor.publish_services();
                    return;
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
            (self.registry.put(record, stored).await).map_err(|error| match crate::bucket::lost_race(&error) {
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
            // A workerd publication installs the port with the rest of its
            // committed fields, never in isolation while the child is private.
            if written.is_ok()
                && entry.created == record.created
                && record.runtime != Some(crate::registry::Runtime::Workerd)
            {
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

    /// The App's view, refused to a deploy token whose `scope` doesn't
    /// reach it, checked against the entry it answers from.
    pub fn get_for(&self, name: &str, scope: Option<&Scope>) -> Result<AppView, Error> {
        let view = {
            let apps = self.apps.lock().unwrap();
            let entry = apps.get(name).ok_or_else(|| not_found(name))?;
            access::reach_app(scope, name, entry.managed_by.as_ref())?;
            entry.view()
        };
        Ok(self.with_service(view))
    }

    /// The App's recent Node output, for a principal confined to `scope`
    /// when it is a deploy token's.
    pub fn logs_for(&self, name: &str, scope: Option<&Scope>) -> Result<Arc<AppLogs>, Error> {
        let apps = self.apps.lock().unwrap();
        let entry = apps.get(name).ok_or_else(|| not_found(name))?;
        access::reach_app(scope, name, entry.managed_by.as_ref())?;
        Ok(entry.logs.clone())
    }

    /// Tells the tailnet node which Apps are live, so each, and only those,
    /// has a service, which tags each App's service carries, and the port of
    /// the App's Node it proxies to, and which Apps' deletes are running, so
    /// their services drain. Called without the `apps` lock held.
    pub(crate) fn publish_services(&self) {
        let _publishing = self.publishing.lock().unwrap();
        if self.bucket.fence().is_cancelled() {
            return;
        }
        self.publish_routes();
        let Some(tailscale) = &self.tailscale else {
            return;
        };
        // An App whose delete is running drains: its Node may still be
        // finishing requests Serve proxied to it.
        let public = self.public.as_ref().map(|public| public.config());
        let apps = (self.apps.lock().unwrap().values())
            .filter(|entry| entry.can_publish())
            .map(|entry| {
                let service = AppService {
                    services: entry.exposure(public).services,
                    port: entry.public_port(),
                    accept_access_cap: entry.deployed.as_ref().is_some_and(|commit| {
                        commit.workers.iter().any(|worker| {
                            worker
                                .access
                                .as_ref()
                                .is_some_and(|access| access.requires_caps)
                        })
                    }),
                    draining: entry.deletion == Deletion::Active,
                };
                (entry.app.name.clone(), service)
            })
            .collect();
        tailscale.set_services(apps);
    }

    /// Tells the public endpoint which Apps are live with a public hostname,
    /// so each, and only those, has a route to its Node, and which Apps'
    /// deletes are running, whose routes drain. Called with every
    /// [`Self::publish_services`], without the `apps` lock held.
    fn publish_routes(&self) {
        let Some(public) = &self.public else {
            return;
        };
        let routes = (self.apps.lock().unwrap().values())
            .filter(|entry| entry.can_publish())
            .filter_map(|entry| {
                let hostnames = entry.exposure(Some(public.config())).hostnames;
                let route = Route {
                    hostnames,
                    port: entry.public_port(),
                    draining: entry.deletion == Deletion::Active,
                };
                (!route.hostnames.is_empty()).then(|| (entry.app.name.clone(), route))
            })
            .collect();
        public.set_routes(routes);
    }

    /// Refuses an App named as the Organism's API Service: an App's name
    /// reserves the Service label for its Workers.
    pub(crate) fn check_tailscale(&self, app: &App) -> Result<(), Error> {
        let api_service = (self.tailscale.as_ref()).and_then(|tailscale| tailscale.api_service());
        if Some(app.name.as_str()) == api_service {
            return Err(Error::Conflict(format!(
                "App {} would take the Tailscale Service svc:{}, which is this Organism's API Service; choose another name",
                app.name, app.name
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
                .delete_incarnation(&name, claim, created, None)
                .await
        })
    }

    async fn delete_incarnation(
        self: &Arc<Self>,
        name: &str,
        claim: Option<Claim>,
        created: u64,
        expected_generation: Option<u64>,
    ) -> Result<(), Error> {
        let (managed_by, current) = self
            .apps
            .lock()
            .unwrap()
            .get(name)
            .map(|entry| (entry.managed_by.clone(), entry.created))
            .ok_or_else(|| not_found(name))?;
        check_incarnation(name, created, current)?;
        state::check_for(claim.as_ref(), name, managed_by.as_ref()).await?;
        let (commit, operators, pending, uncertain) = {
            let mut apps = self.apps.lock().unwrap();
            self.refuse_while_closing()?;
            let entry = apps.get_mut(name).ok_or_else(|| not_found(name))?;
            // The App checked above, not one created again under its name
            // meanwhile; once it is deleting, no other can take its name.
            check_incarnation(name, created, entry.created)?;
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
        let Some((record, node, workerd)) = self.apps.lock().unwrap().get(name).map(|entry| {
            let mut record = entry.record();
            record.deleting = pending;
            (record, entry.node.clone(), entry.workerd.clone())
        }) else {
            return Err(not_found(name));
        };
        let drain = || async {
            if let Some(node) = &node {
                node.stop(Shutdown::Preserve).await;
            }
            if let Some(instance) = &workerd {
                instance.stop().await;
            }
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
            if pending {
                self.schedule_cleanup(name, created, &error);
            } else {
                let landed = uncertain || self.unrepaired.lock().unwrap().contains_key(name);
                // A tombstone may have landed. Stop the Nodes, which turn
                // new requests away while they drain, and keep the delete
                // active until they have stopped so a retry cannot overlap
                // their drain.
                if landed {
                    drain().await;
                }
                if let Some(entry) = self.apps.lock().unwrap().get_mut(name) {
                    if landed {
                        entry.deletion = Deletion::Uncertain;
                    } else {
                        entry.deletion = Deletion::Live;
                        entry.operators.send_replace(false);
                    }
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
        drain().await;
        // A tombstone can commit just before the lease is lost, including
        // during the Node drain. Keep it delete-only for another authorized
        // DELETE rather than removing the Prefix under a stale lease.
        // Once pending, the stopped Node's service no longer drains.
        if let Err(error) = state::check_for(claim.as_ref(), name, managed_by.as_ref()).await {
            self.schedule_cleanup(name, created, &error);
            self.publish_services();
            return Err(error);
        }

        if let Err(error) = self.finish_delete(&tombstone).await {
            // The Nodes are stopped; a retried delete finishes the job.
            self.schedule_cleanup(name, created, &error);
            self.publish_services();
            return Err(error);
        }
        self.apps.lock().unwrap().remove(name);
        self.changed.notify_one();
        self.publish_services();
        // The App is gone either way; the answer says whether the deploy
        // that asked still held its lease.
        state::check(claim.as_ref()).await.map_err(|refused| {
            refused.map_conflict(|why| format!(
                "App {name} was deleted, but the delete's Stack lease was lost before it finished: {why}"
            ))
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
            let delay = entry.retry.delay(None, Duration::ZERO);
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
                _ = supervisor.delete_incarnation(&name, None, created, Some(generation)) => {}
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
            let credentials = self.celld.credentials();
            (credentials.prefix_bucket(name, &self.bucket)?)
                .delete_prefix(name)
                .await
                .with_context(|| format!("delete Prefix {name}"))?;
            // Only once the Prefix is gone, so a retry can still delete it;
            // the App's Nodes have stopped by now.
            let removed = credentials.remove_bucket(name, &self.bucket);
            lease::guard(self.registry.fence(), removed).await?;
            lease::guard(self.registry.fence(), credentials.revoke(name)).await?;
            // Under the broker's lock: a change that saw the App live has
            // landed by now, and every later one sees it deleting.
            let held = self.secrets.lock(name).await;
            self.secrets.delete(&held, name).await?;
            // The App is no longer live, so the tailnet node has stopped
            // taking its service up; only the lease holder changes it.
            if let Some(tailscale) = &self.tailscale {
                // The App's own Services, and its Workers' since a Commit
                // of `workers`.
                let mut labels: Vec<String> =
                    tombstone.app.service_labels().map(str::to_string).collect();
                let exposure =
                    exposure::Exposure::of(&tombstone.app, tombstone.deployed.as_ref(), None);
                for label in exposure.labels() {
                    if !labels.iter().any(|known| known == label) {
                        labels.push(label.to_string());
                    }
                }
                let removed = tailscale.remove_services(name, &labels);
                lease::guard(self.registry.fence(), removed).await?;
            }
            if let Some(public) = &self.public {
                lease::guard(self.registry.fence(), public.remove_route(name)).await?;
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
        self.require_broker()?;
        let (created, managed_by) =
            self.live_entry(name, |entry| (entry.created, entry.managed_by.clone()))?;
        state::check_for(claim.as_ref(), name, managed_by.as_ref()).await?;
        let held = self.broker_lock(name).await?;
        check_incarnation(name, created, self.live_entry(name, |entry| entry.created)?)?;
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
        self.require_broker()?;
        Ok(self.secrets.lock(name).await)
    }

    /// Refuses a broker route when the daemon brokers no secrets.
    fn require_broker(&self) -> Result<(), Error> {
        if !self.secrets.configured() {
            return Err(Error::Conflict(secrets::not_configured()));
        }
        Ok(())
    }

    /// Runs `read` on the App's entry, failing when the App doesn't exist or
    /// is being deleted.
    fn live_entry<T>(&self, name: &str, read: impl FnOnce(&mut Entry) -> T) -> Result<T, Error> {
        let mut apps = self.apps.lock().unwrap();
        Ok(read(live_in_mut(&mut apps, name)?))
    }

    /// Starts a celld operator command against the App's Fleet, refused to
    /// a deploy token whose `scope` doesn't reach the App it runs against.
    pub fn operator(
        &self,
        name: &str,
        args: &[String],
        scope: Option<&Scope>,
    ) -> Result<Operator, Error> {
        crate::celld::check_operator_args(args).map_err(Error::Invalid)?;
        let apps = self.apps.lock().unwrap();
        // Under the lock `close` sets it with, so a command either starts
        // before a fence cancels every App's commands or not at all.
        self.refuse_while_closing()?;
        let entry = live_in(&apps, name)?;
        access::reach_app(scope, name, entry.managed_by.as_ref())?;
        if entry.runtime != Some(crate::registry::Runtime::Celld) {
            return Err(Error::Conflict(format!("App {name} does not run celld")));
        }
        let credentials = self.app_credentials(name).map_err(|error| {
            Error::Conflict(format!("App {name} can't run celld commands yet: {error}"))
        })?;
        let child = self
            .celld
            .operator(&self.fleet_bucket(name), args, &credentials)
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
        tokio::join!(
            futures::future::join_all(nodes.iter().map(|node| node.stop(Shutdown::Preserve))),
            self.workerd_tasks.closed(),
        );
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
            self.workerd_tasks.closed(),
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
    /// Node is down; a Node that lost its port moves the App to a new block
    /// at once, up to a small cap. While the App Rolls, its two Nodes share
    /// its block, so a Node restarts only in its own slot, with the backoff.
    fn supervise(self: &Arc<Self>, app: String, node: Arc<Node>) {
        let weak = Arc::downgrade(self);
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
                let Some(supervisor) = weak.upgrade() else {
                    return;
                };
                let rolling = {
                    let apps = supervisor.apps.lock().unwrap();
                    if !supervisor.holds(&apps, &app, &node) {
                        return;
                    }
                    rolls(&apps[&app])
                };
                let prefix = format!("[{app}/{}]", node.name);
                // A Node that lost its public port moves to a new block at
                // once, unless a Roll holds the App to its block.
                let moving = !spawn_failed && !rolling && node.lost_public_port();
                port_restarts = if moving { port_restarts + 1 } else { 0 };
                if port_restarts > PORT_COLLISION_RESTARTS {
                    let failure = node.failure().unwrap_or_default();
                    node.set_failure(format!(
                        "{failure}; gave up after {PORT_COLLISION_RESTARTS} restarts on new ports"
                    ));
                    supervisor.changed.notify_one();
                    return;
                }
                let delay = if moving {
                    Duration::ZERO
                } else if spawn_failed {
                    backoff.delay(None, Duration::ZERO)
                } else {
                    backoff.node_delay(node.exit_code(), node.started.elapsed(), &node.env)
                };
                if !moving {
                    log_line(
                        true,
                        &prefix,
                        &format!("organism: restarting in {}s", delay.as_secs_f32()),
                    );
                    node.set_restart(Some(delay));
                    supervisor.changed.notify_one();
                }
                // Not kept through the wait, so the Supervisor can go.
                drop(supervisor);
                tokio::time::sleep(delay).await;

                // A start held for the App's Commit waits until the Commit
                // finishes or rolls back, then goes ahead at once.
                let mut announced = false;
                loop {
                    let Some(supervisor) = weak.upgrade() else {
                        return;
                    };
                    let (waiting, created) = {
                        let apps = supervisor.apps.lock().unwrap();
                        if !supervisor.holds(&apps, &app, &node) {
                            return;
                        }
                        (held_starts(&apps[&app]), apps[&app].created)
                    };
                    if let Some(mut held) = waiting {
                        if !std::mem::replace(&mut announced, true) {
                            log_line(
                                true,
                                &prefix,
                                "organism: restart held until the App's Commit finishes or is rolled back",
                            );
                            node.set_restart(None);
                            supervisor.changed.notify_one();
                        }
                        drop(supervisor);
                        // The App's removal drops the sender, which ends the
                        // wait as well.
                        let _ = held.wait_for(|held| !held).await;
                        continue;
                    }
                    let base = supervisor.node_base(&app, created).await;
                    let mut apps = supervisor.apps.lock().unwrap();
                    // Held again since it was checked.
                    if !supervisor.holds(&apps, &app, &node) || held_starts(&apps[&app]).is_some() {
                        continue;
                    }
                    // The Node starts again as itself, in its own slot unless
                    // celld lost its port or something else holds it now, and
                    // never outside its block while a Roll runs.
                    let port = node.public.port();
                    let placement = match (rolls(&apps[&app]), node.lost_public_port()) {
                        (true, _) => Placement::Stay(port),
                        (false, true) => Placement::Move(port),
                        (false, false) => Placement::Keep(port),
                    };
                    let config = &apps[&app].app;
                    let spawned = base.and_then(|base| {
                        supervisor.spawn_node(
                            &apps,
                            config,
                            node.generation,
                            node.restarts + 1,
                            placement,
                            base,
                        )
                    });
                    match spawned {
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
                            apps.get_mut(&app).expect("checked above").node =
                                Some(replacement.clone());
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
                    break;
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

    /// The bucket credentials App `app` was issued, which every celld
    /// process of its Fleet holds.
    fn app_credentials(&self, app: &str) -> anyhow::Result<crate::config::Credentials> {
        self.celld
            .credentials()
            .get(app)
            .with_context(|| format!("App {app} has no storage credentials issued yet"))
    }

    /// The App's Fleet as celld names it: `<bucket>/<prefix>`, in the App's
    /// own bucket when it has one.
    fn fleet_bucket(&self, app: &str) -> String {
        let bucket = self.celld.credentials().bucket(app);
        format!("{}/{app}", bucket.as_deref().unwrap_or(&self.bucket_name))
    }

    fn app_dir(&self, app: &str) -> PathBuf {
        self.data_dir.join("apps").join(app)
    }

    /// Deletes the data directories of every generation of the App's Node
    /// but `generation`: what a daemon that died mid-Roll left behind, either
    /// the Roll's Node or, once the Registry named it, the one it replaced.
    #[allow(dead_code, reason = "used by runtime-specific restore paths")]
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
    /// config, the App's or a Roll's, and its share of the host, on its
    /// generation's slot of the App's block as `placement` allows, confined
    /// by `base` with the Node's own rules added. A Node never starts
    /// unconfined while the sandbox is on.
    fn spawn_node(
        &self,
        apps: &BTreeMap<String, Entry>,
        app: &App,
        generation: u64,
        restarts: u32,
        placement: Placement,
        base: Option<BaseRuleset>,
    ) -> anyhow::Result<Node> {
        let node = generation.to_string();
        let (public, operator) = self.node_ports(apps, &app.name, generation, placement)?;
        if let Some(entry) = apps.get(&app.name) {
            if entry.access_commit_pending {
                bail!("the App's Worker Access Commit has not finished");
            }
            if entry.deployed.as_ref().is_some_and(commit::gated_access)
                && (self.sandbox.is_none() || base.is_none() || !public.ip().is_loopback())
            {
                bail!("Worker Access requires a Landlock-confined Node on a loopback listener");
            }
        }
        let data_dir = self.node_dir(&app.name, generation);
        let sandbox = match (&self.sandbox, base) {
            (None, _) => None,
            (Some(_), Some(base)) => Some(base.for_node(&app.name, &data_dir, public.port())?),
            (Some(_), None) => bail!("the sandbox has no ruleset for the Node"),
        };
        let logs = (apps.get(&app.name).map(|entry| entry.logs.clone()))
            .context("the App is not tracked")?;
        let mut node = self.celld.spawn(NodeSpec {
            app: app.name.clone(),
            // Stable across restarts, so celld can reload cleanly, and unique
            // across Apps sharing the host.
            id: format!("{}.{node}", app.name),
            generation,
            bucket: self.fleet_bucket(&app.name),
            public,
            operator,
            data_dir,
            env: self.node_env(apps, app)?,
            credentials: self.app_credentials(&app.name)?,
            sandbox,
            logs,
            name: node,
        })?;
        node.restarts = restarts;
        Ok(node)
    }

    /// The public and operator ports of App `app`'s Node of `generation`:
    /// its slot of the block `placement` names, while the range still holds
    /// that block, no other App's Node or record holds it, no reserved port
    /// is in it, and nothing else is bound to the slot's ports. Else, as
    /// `placement` allows, its slot of the next free block after it.
    fn node_ports(
        &self,
        apps: &BTreeMap<String, Entry>,
        app: &str,
        generation: u64,
        placement: Placement,
    ) -> anyhow::Result<(SocketAddr, SocketAddr)> {
        let taken = self.allocated_blocks(apps, app);
        let (Placement::Keep(port) | Placement::Stay(port) | Placement::Move(port)) = placement;
        let block = self.port_range.block_of(port);
        let kept = block
            .filter(|_| !matches!(placement, Placement::Move(_)))
            .filter(|block| self.usable(*block, &taken))
            .and_then(|block| free_slot(slot(block, generation)));
        if let Some(ports) = kept {
            return Ok(ports);
        }
        if let Placement::Stay(_) = placement {
            return Err(SlotTaken(block.map_or(port, |block| slot(block, generation))).into());
        }
        let after = block.map_or(port, |block| block.wrapping_add(BLOCK_PORTS));
        self.free_block(&taken, after, block, generation)
    }

    /// The public port of slot A of a free block for the new App `app`,
    /// after a random port of the range, so daemons sharing a host rarely
    /// pick alike.
    fn new_block(&self, apps: &BTreeMap<String, Entry>, app: &str) -> anyhow::Result<u16> {
        let range = self.port_range;
        let bytes = crate::token::random::<2>()?;
        let span = u32::from(range.last - range.first) + 1;
        let offset = u32::from(u16::from_ne_bytes(bytes)) % span;
        let taken = self.allocated_blocks(apps, app);
        let (public, _) = self.free_block(&taken, range.first + offset as u16, None, 0)?;
        Ok(public.port())
    }

    /// The slot of `generation` in the first usable block from the one
    /// holding `start` on, other than `skip`, whose ports nothing is bound
    /// to. The block's other slot may be taken: a Roll would then fail.
    fn free_block(
        &self,
        taken: &HashSet<u16>,
        start: u16,
        skip: Option<u16>,
        generation: u64,
    ) -> anyhow::Result<(SocketAddr, SocketAddr)> {
        self.port_range
            .blocks_from(start)
            .filter(|block| Some(*block) != skip && self.usable(*block, taken))
            .find_map(|block| free_slot(slot(block, generation)))
            .ok_or_else(|| PortsExhausted(self.port_range).into())
    }

    /// Whether `block` is free of other Apps and of reserved ports.
    fn usable(&self, block: u16, taken: &HashSet<u16>) -> bool {
        !taken.contains(&block)
            && !(self.reserved.iter()).any(|port| self.port_range.block_of(*port) == Some(block))
    }

    /// The block of every App but `except`: each one its Nodes hold,
    /// including the Nodes of an App being deleted, until its entry is gone,
    /// and the one each live App's Registry record names, so a Node not
    /// started yet, during a restore or while its start is retried, keeps
    /// its block.
    fn allocated_blocks(&self, apps: &BTreeMap<String, Entry>, except: &str) -> HashSet<u16> {
        apps.iter()
            .filter(|(name, _)| name.as_str() != except)
            .flat_map(|(_, entry)| {
                // An Active workerd DELETE can still be refused before its
                // tombstone. Keep its recorded port even if the racing Commit
                // reaped an unpublished child or the Instance was already down.
                let recorded = (entry.deletion == Deletion::Live
                    || (entry.deletion == Deletion::Active
                        && entry.runtime == Some(crate::registry::Runtime::Workerd)))
                .then_some(entry.port);
                entry
                    .nodes()
                    .map(|node| node.public.port())
                    .chain(
                        entry
                            .workerd
                            .iter()
                            .filter(|node| node.running())
                            .map(|node| node.port),
                    )
                    .chain(entry.workerd_pending_port)
                    .chain(recorded)
                    .collect::<Vec<_>>()
            })
            .filter_map(|port| self.port_range.block_of(port))
            .collect()
    }

    /// The environment a Node of `app` starts with: the App's own, less any
    /// key organism controls (which only a record restored from before its
    /// refusal holds; see `App::restored`), its share
    /// of the host, and its OTEL service name, the daemon's epoch GC grace and
    /// its idle eviction, resident-cell cap and request body limit unless the
    /// App sets them.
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
        let mut env: BTreeMap<String, String> = (app.env.iter())
            .filter(|(key, _)| !celld::controlled_env(key))
            .map(|(key, value)| (key.clone(), value.clone()))
            .collect();
        env.entry("OTEL_SERVICE_NAME".to_string())
            .or_insert_with(|| app.name.clone());
        if let Some(seconds) = self.ltx_retention_seconds {
            env.entry(celld::LTX_RETENTION_ENV.to_string())
                .or_insert_with(|| seconds.to_string());
        }
        for (key, value) in &self.node_limits {
            env.entry(key.to_string()).or_insert_with(|| value.clone());
        }
        env.insert(celld::MAX_RSS_ENV.to_string(), share.memory_mb.to_string());
        env.insert(
            celld::PLACEMENT_WEIGHT_ENV.to_string(),
            share.placement_weight.to_string(),
        );
        Ok(env.into_iter().collect())
    }
}

impl Error {
    pub fn message(&self) -> String {
        match self {
            Self::Invalid(message)
            | Self::Forbidden(message)
            | Self::NotFound(message)
            | Self::Conflict(message) => message.clone(),
            Self::Internal(error) => format!("{error:#}"),
        }
    }

    /// A conflict reworded by `reword`; any other error as it is.
    fn map_conflict(self, reword: impl FnOnce(String) -> String) -> Self {
        match self {
            Self::Conflict(why) => Self::Conflict(reword(why)),
            other => other,
        }
    }

    /// An internal error with `context` added; any other error as it is.
    fn context(self, context: String) -> Self {
        match self {
            Self::Internal(error) => Self::Internal(error.context(context)),
            other => other,
        }
    }
}

/// Every App whose Nodes count against the host budget.
fn live(apps: &BTreeMap<String, Entry>) -> impl Iterator<Item = &App> {
    apps.values()
        .filter(|entry| entry.deletion == Deletion::Live)
        .map(|entry| &entry.app)
}

/// The incarnation of the App `name`, even one still being deleted.
fn delete_target(apps: &BTreeMap<String, Entry>, name: &str) -> Result<u64, Error> {
    apps.get(name)
        .map(|entry| entry.created)
        .ok_or_else(|| not_found(name))
}

/// Refuses a request for incarnation `expected` of the App once `current`,
/// another incarnation, holds its name.
fn check_incarnation(name: &str, expected: u64, current: u64) -> Result<(), Error> {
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

/// The refusal for a request whose App was deleted and created again under
/// its name while the request waited.
fn replaced(name: &str) -> Error {
    Error::Conflict(format!(
        "App {name} was deleted and created again while this request waited"
    ))
}

/// Refuses a name an App, even one still being deleted, already holds.
fn conflict(apps: &BTreeMap<String, Entry>, name: &str) -> Result<(), Error> {
    match apps.get(name) {
        None => Ok(()),
        Some(existing) if existing.deletion != Deletion::Live => Err(Error::Conflict(format!(
            "App {name} is still being deleted"
        ))),
        Some(_) => Err(Error::Conflict(format!("App {name} already exists"))),
    }
}

/// Refuses creating `app` when its name, which reserves that Tailscale
/// Service label for its Workers, is a Worker Service another App holds,
/// live or still being deleted: each label names one Tailscale Service,
/// `svc:<label>`. Another App holds each label it is exposed under, or a
/// Commit under way adds.
fn service_conflict(apps: &BTreeMap<String, Entry>, app: &App) -> Result<(), Error> {
    for other in apps.values().filter(|entry| entry.app.name != app.name) {
        let holds = other.holds(None);
        let workers: Vec<&str> = (holds.labels())
            .filter(|label| *label != other.app.name)
            .collect();
        if workers.contains(&app.name.as_str()) {
            return Err(Error::Conflict(format!(
                "App {} would take the Tailscale Service svc:{}, which is a Worker Service of App {}; choose another name",
                app.name, app.name, other.app.name
            )));
        }
    }
    Ok(())
}

impl Drop for Entry {
    fn drop(&mut self) {
        self.logs.close();
    }
}

/// The scripts `deployed` deploys its Workers under, which their console
/// tags name (ADR 0018), the router's among them.
pub(crate) fn deployed_scripts<'a>(
    deployed: impl IntoIterator<Item = &'a Deployed>,
) -> impl Iterator<Item = String> {
    deployed
        .into_iter()
        .flat_map(|deployed| deployed.workers.iter())
        .filter_map(|worker| match worker.router {
            true => Some(commit::ROUTER_SCRIPT.to_owned()),
            false => worker.script.clone(),
        })
}

impl Entry {
    fn new(record: Record) -> Self {
        let logs = Arc::new(AppLogs::default());
        logs.set_scripts(deployed_scripts(&record.deployed));
        Self {
            app: record.app,
            managed_by: record.managed_by,
            previous_owner: record.previous_owner,
            class_keys: record.class_keys,
            node: None,
            workerd: None,
            workerd_pending_port: None,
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
            deployed: record.deployed,
            runtime: record.runtime,
            committing: record.committing,
            access_commit_pending: record.access_commit_pending,
            exposing: None,
            held: watch::Sender::new(false),
            rollback_error: None,
            migration_error: record.migration_error,
            rolling_back: record.rolling_back,
            rollback_failures: 0,
            rollback_log_reason: None,
            rollback_generation: 0,
            stored: record.stored,
            commit: Arc::default(),
            logs,
            operators: watch::Sender::new(false),
            retry: Backoff::default(),
            cleanup_failures: 0,
            cleanup_error: None,
            cleanup_log_reason: None,
            next_cleanup_retry: None,
            cleanup_generation: 0,
        }
    }

    fn can_publish(&self) -> bool {
        matches!(self.deletion, Deletion::Live | Deletion::Active)
            && match self.runtime {
                Some(crate::registry::Runtime::Celld) => true,
                Some(crate::registry::Runtime::Workerd) => {
                    self.workerd.as_ref().is_some_and(|node| node.running())
                }
                None => false,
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
            runtime: self.runtime,
            managed_by: self.managed_by.clone(),
            previous_owner: self.previous_owner.clone(),
            class_keys: self.class_keys.clone(),
            version: self.version.clone(),
            artifact: self.artifact.clone(),
            deployed: self.deployed.clone(),
            committing: self.committing.clone(),
            access_commit_pending: self.access_commit_pending,
            migration_error: self.migration_error.clone(),
            rolling_back: self.rolling_back,
            created: self.created,
            generation: self.generation,
            port: self.public_port(),
            deleting: self.deletion != Deletion::Live,
            deleted: false,
            nonce: String::new(),
            stored: None,
        }
    }

    /// The Workers its last Commit deployed, as recorded in `deployed`.
    fn worker_views(&self) -> Vec<WorkerView> {
        (self.deployed.as_ref())
            .map(|deployed| commit::worker_views(&self.app.name, deployed))
            .unwrap_or_default()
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
            previous_owner: self.previous_owner.clone(),
            managed_by: self.managed_by.clone(),
            memory_mb: self.app.memory_mb,
            placement_weight: self.app.placement_weight,
            env: self.app.env.clone(),
            deleting: self.deletion != Deletion::Live,
            cleanup_error: self.cleanup_error.clone(),
            next_cleanup_retry,
            cleanup_retry_remaining_ms,
            start_error: self.start_error.clone(),
            rollback_error: self.rollback_error.clone(),
            migration_error: self.migration_error.clone(),
            version: self.version.clone(),
            artifact: self.artifact.clone(),
            workers: self.worker_views(),
            default_script: (self.deployed.as_ref())
                .and_then(|deployed| deployed.default_script.clone()),
            port: self.public_port(),
            nodes: self
                .nodes()
                .map(|node| NodeView {
                    name: node.name.clone(),
                    id: node.id.clone(),
                    generation: node.generation,
                    pid: node.pid,
                    public_port: node.public.port(),
                    internal_port: node.announced_operator().map(|address| address.port()),
                    running: node.running(),
                    healthy: node.healthy(),
                    exit_code: node.exit_code(),
                    error: node.failure(),
                    restarts: node.restarts,
                    memory_mb: env_setting(&node.env, celld::MAX_RSS_ENV),
                    placement_weight: env_setting(&node.env, celld::PLACEMENT_WEIGHT_ENV),
                    uptime_seconds: node.running().then(|| node.started.elapsed().as_secs()),
                    backoff: node.restart().map(|(at, delay)| BackoffView {
                        delay_ms: delay.as_millis() as u64,
                        remaining_ms: at.saturating_duration_since(Instant::now()).as_millis()
                            as u64,
                    }),
                    sandboxed: node.sandboxed,
                    celld: None,
                })
                .chain(
                    self.workerd
                        .iter()
                        .map(|node| node.view(&self.app.name, self.generation)),
                )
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
                    .and_then(|node| env_setting(&node.env, celld::MAX_RSS_ENV)),
                error: roll.error.clone(),
            }),
            // Filled in by `Supervisor::with_service`, which holds them.
            storage_credentials: None,
        }
    }
}

/// A receiver that learns when the App's held Node starts are let go, while
/// they are held.
fn held_starts(entry: &Entry) -> Option<watch::Receiver<bool>> {
    (*entry.held.borrow()).then(|| entry.held.subscribe())
}

/// The number `env`, a Node's environment, sets `key` to.
fn env_setting(env: &[(String, String)], key: &str) -> Option<u64> {
    env.iter()
        .find(|(name, _)| name == key)
        .and_then(|(_, value)| value.parse().ok())
}

/// Where in its App's block a Node starts, named by a port in that block.
#[derive(Clone, Copy)]
enum Placement {
    /// Its generation's slot of the block, else that slot of the next free
    /// block: a Node starting, or starting again as itself.
    Keep(u16),
    /// Its generation's slot of the block, or the start fails: a Roll's
    /// Node, and a restart while a Roll runs, as both Nodes share the block.
    Stay(u16),
    /// Its generation's slot of the next free block after it: a Node whose
    /// celld lost its public port.
    Move(u16),
}

/// The public port of the Node of `generation` in an App's `block`: slot A,
/// the block's first port, for an even generation, and slot B, its third,
/// for an odd one, so a Roll's two Nodes never share one. Its operator port
/// is the next.
fn slot(block: u16, generation: u64) -> u16 {
    block + if generation.is_multiple_of(2) { 0 } else { 2 }
}

/// Whether an App runs a Roll, whose Node shares its block.
fn rolls(entry: &Entry) -> bool {
    (entry.roll.as_ref()).is_some_and(|roll| roll.node.is_some())
}

/// `celld.portRange` has no block left for an App.
#[derive(Debug)]
struct PortsExhausted(PortRange);

impl std::fmt::Display for PortsExhausted {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "celld.portRange {} has no free port block: other Apps hold or other processes bind every one",
            self.0
        )
    }
}

impl std::error::Error for PortsExhausted {}

/// The slot of the App's block a Node must start in, whose public port this
/// is, is taken.
#[derive(Debug)]
struct SlotTaken(u16);

impl std::fmt::Display for SlotTaken {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "public port {} or operator port {}, the Node's slot of the App's port block, is taken",
            self.0,
            self.0.wrapping_add(1)
        )
    }
}

impl std::error::Error for SlotTaken {}

/// A Node of App `name` that could not start: a conflict when the port
/// range is exhausted or the Node's slot is taken, which the operator
/// resolves, else an internal error.
fn start_failed(name: &str, error: anyhow::Error) -> Error {
    if let Some(exhausted) = error.downcast_ref::<PortsExhausted>() {
        return Error::Conflict(format!("App {name}: {exhausted}"));
    }
    match error.downcast_ref::<SlotTaken>() {
        Some(taken) => Error::Conflict(format!("App {name}: {taken}")),
        None => Error::Internal(error),
    }
}

fn loopback(port: u16) -> SocketAddr {
    SocketAddr::from((Ipv4Addr::LOCALHOST, port))
}

/// Whether nothing is bound to the loopback `port` now. organismd picks
/// ports before celld binds them; a process outside organismd can still
/// take one first, and supervision handles the Node's bind failure.
fn bindable(port: u16) -> bool {
    TcpListener::bind(loopback(port)).is_ok()
}

/// The public port `public` and the operator port after it, when nothing is
/// bound to either.
fn free_slot(public: u16) -> Option<(SocketAddr, SocketAddr)> {
    let operator = public.checked_add(1)?;
    (bindable(public) && bindable(operator)).then(|| (loopback(public), loopback(operator)))
}

fn remove_dir(dir: &std::path::Path) -> anyhow::Result<()> {
    match std::fs::remove_dir_all(dir) {
        Err(error) if error.kind() != std::io::ErrorKind::NotFound => {
            Err(error).with_context(|| format!("remove {}", dir.display()))
        }
        _ => Ok(()),
    }
}

#[cfg(test)]
mod port_tests {
    use super::*;

    /// A Supervisor whose `celld.portRange` is three blocks of free ports,
    /// below the kernel's ephemeral range so no other test's socket takes
    /// one meanwhile.
    fn supervisor() -> (Supervisor, u16) {
        let seed = crate::token::random::<2>().map(u16::from_ne_bytes).unwrap();
        let first = (0..225)
            .map(|step| 30000 + (seed.wrapping_add(step) % 225) * 3 * BLOCK_PORTS)
            .find(|first| (0..3 * BLOCK_PORTS).all(|offset| bindable(first + offset)))
            .expect("twelve free consecutive ports");
        let config = crate::config::Config::parse(
            r#"{"bucket":"test-ports","endpoint":"http://127.0.0.1:1","celld":{"version":"test"},"budget":{"memoryMb":2048,"placementWeight":64}}"#,
        )
        .unwrap();
        let credentials = crate::config::Credentials {
            access_key_id: "test".to_string(),
            secret_access_key: "test".to_string(),
            session_token: None,
        };
        let bucket = Bucket::new(&config, &credentials).unwrap();
        let supervisor = Supervisor::new(
            Celld::new(
                &config,
                PathBuf::from("celld"),
                Arc::new(crate::storage::AppCredentials::new(&config, &credentials, None).unwrap()),
            )
            .unwrap(),
            bucket.clone(),
            config.bucket.clone(),
            config.data_dir.clone(),
            config.budget.clone(),
            Registry::new(bucket.clone()),
            Arc::new(Broker::new(bucket, None, None)),
        )
        .with_port_range(PortRange {
            first,
            last: first + 3 * BLOCK_PORTS - 1,
        });
        (supervisor, first)
    }

    /// The Apps, each tracked with the public port its record names.
    fn apps(ports: &[(&str, u16)]) -> BTreeMap<String, Entry> {
        (ports.iter())
            .map(|(name, port)| {
                let record: Record = serde_json::from_value(serde_json::json!({
                    "app": { "name": name },
                    "created": 1,
                    "generation": 0,
                    "port": port
                }))
                .unwrap();
                (name.to_string(), Entry::new(record))
            })
            .collect()
    }

    fn public(result: anyhow::Result<(SocketAddr, SocketAddr)>) -> u16 {
        let (public, operator) = result.unwrap();
        assert_eq!(operator.port(), public.port() + 1);
        public.port()
    }

    #[test]
    fn generations_alternate_between_a_blocks_slots() {
        assert_eq!(slot(100, 0), 100);
        assert_eq!(slot(100, 1), 102);
        assert_eq!(slot(100, 2), 100);
    }

    #[test]
    fn a_node_keeps_its_slot_of_its_apps_block() {
        let (supervisor, first) = supervisor();
        let block = first + BLOCK_PORTS;
        let apps = apps(&[("shop", block)]);
        for generation in [0, 1] {
            for placement in [Placement::Keep(block + 1), Placement::Stay(block + 3)] {
                let port = public(supervisor.node_ports(&apps, "shop", generation, placement));
                assert_eq!(port, slot(block, generation));
            }
        }
    }

    #[test]
    fn a_taken_slot_moves_the_app_to_the_next_free_block_unless_it_must_stay() {
        let (supervisor, first) = supervisor();
        let apps = apps(&[("shop", first), ("other", first + BLOCK_PORTS)]);
        let _squatter = TcpListener::bind(loopback(first + 3)).unwrap();
        let port = public(supervisor.node_ports(&apps, "shop", 1, Placement::Keep(first)));
        assert_eq!(port, slot(first + 2 * BLOCK_PORTS, 1));
        let error = supervisor
            .node_ports(&apps, "shop", 1, Placement::Stay(first))
            .unwrap_err();
        assert_eq!(
            error.to_string(),
            format!(
                "public port {} or operator port {}, the Node's slot of the App's port block, is taken",
                first + 2,
                first + 3
            )
        );
        // Slot A is free, but a Node that lost its port leaves the block.
        let port = public(supervisor.node_ports(&apps, "shop", 0, Placement::Move(first)));
        assert_eq!(port, first + 2 * BLOCK_PORTS);
    }

    #[test]
    fn no_block_holds_another_apps_ports_or_a_reserved_port() {
        let (supervisor, first) = supervisor();
        let supervisor = supervisor.with_reserved_ports(vec![first + 2 * BLOCK_PORTS + 3]);
        // Any port of a block holds it.
        let apps = apps(&[("one", first + 2), ("two", first + BLOCK_PORTS)]);
        let error = supervisor.new_block(&apps, "shop").unwrap_err();
        assert!(
            error.to_string().contains("has no free port block"),
            "{error}"
        );
        let error = supervisor
            .node_ports(&apps, "shop", 0, Placement::Keep(first + 2 * BLOCK_PORTS))
            .unwrap_err();
        assert!(error.downcast_ref::<PortsExhausted>().is_some(), "{error}");
        let freed = apps.into_iter().filter(|(name, _)| name != "one").collect();
        assert_eq!(supervisor.new_block(&freed, "shop").unwrap(), first);
    }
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
            Celld::new(
                &config,
                PathBuf::from("celld"),
                Arc::new(crate::storage::AppCredentials::new(&config, &credentials, None).unwrap()),
            )
            .unwrap(),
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
}
