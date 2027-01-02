//! Keeps each App's Instances running and tears them down with the App.

mod assets;
pub(crate) mod backoff;
mod change;
mod commit;
mod convert;
mod copy;
mod events;
mod exposure;
mod metrics;
pub use commit::{CommitSecrets, CommitWorker, WorkerView};
pub(crate) use commit::{WorkerRole, worker_views};
pub use convert::Unsettled;
pub(crate) use copy::{Destination, Staged, free_space, imports_dir};
pub use metrics::Range as MetricsRange;
pub(crate) mod d1;
mod deploys;
pub(crate) mod operator;
pub(crate) mod outbound;
mod resources;
mod status;
mod tailnet_policy;
mod usage;
mod workerd_instance;

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::net::{Ipv4Addr, SocketAddr, TcpListener};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, Weak};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use anyhow::Context;

use crate::metrics::Metrics;
use crate::metrics::saver::{self, Saver};
use crate::storage::StorageAccess;
use object_store::UpdateVersion;
use serde::Serialize;
use tokio::sync::watch;
use tokio_util::sync::CancellationToken;

use crate::access::{self, Scope};
use crate::app::{App, ManagedBy};
use crate::bucket::Bucket;
use crate::config::{BLOCK_PORTS, Budget, PortRange, SandboxMode};
use crate::lease;
use crate::log::AppLogs;
use crate::metrics::receiver::Receivers;
use crate::public::{Public, Route};
use crate::registry::{Deployed, Layout, Machine, Record, Registry};
use crate::sandbox::{BaseRuleset, Sandbox, SandboxView};
use crate::secrets::{self, Sealer};
use crate::state::Authority;
use crate::tailscale::{
    AppMachine, AppService, Copies, MachineTarget, MachineView, ServedService, ServiceExposure,
    Tailscaled, machine_state_dir,
};
use crate::workerd::cgroup::CgroupStats;
use backoff::Backoff;
use usage::StorageUse;
use workerd_instance::WorkerdInstance;

/// How often organismd tries to rewrite an App's Registry record after a
/// write to it failed or was abandoned.
const REPAIR_ATTEMPTS: usize = 3;

/// The most bytes of Artifact configs organismd keeps for all Apps together.
const CONFIG_CACHE_BYTES: usize = 32 * 1024 * 1024;

/// What keeping one config takes besides its id and JSON: the map's slot,
/// the `Arc`'s counts and the allocator's share, rounded up.
const CONFIG_OVERHEAD_BYTES: usize = 128;

fn config_bytes(id: &str, config: &commit::ArtifactConfig) -> usize {
    CONFIG_OVERHEAD_BYTES + id.len() + config.get().len()
}

/// Keeps the config of the Artifact `id` for the App `name`, if the App is
/// live, still names that Artifact, and the configs of all `apps` stay within
/// `budget` bytes. One that isn't kept is read again when next asked for.
fn keep_config(
    apps: &mut BTreeMap<String, Entry>,
    name: &str,
    id: &str,
    config: &Arc<commit::ArtifactConfig>,
    budget: usize,
) {
    let kept: usize = (apps.values().flat_map(|entry| &entry.configs))
        .map(|(id, config)| config_bytes(id, config))
        .sum();
    if let Some(entry) = apps.get_mut(name)
        && entry.deletion == Deletion::Live
        && entry.names_artifact(id)
        && !entry.configs.contains_key(id)
        && kept + config_bytes(id, config) <= budget
    {
        entry.configs.insert(id.to_owned(), config.clone());
    }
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

pub enum Error {
    Invalid(String),
    /// The request's API token was revoked or expired before it finished.
    Unauthorized(String),
    /// An authenticated API token whose role or Scope doesn't reach what it
    /// asked for (ADR 0016).
    Forbidden(String),
    NotFound(String),
    Conflict(String),
    Internal(anyhow::Error),
}

pub struct Supervisor {
    storage: StorageAccess,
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
    /// The loopback endpoint Instances reach the store through; without one
    /// they reach it directly.
    endpoint: Option<Arc<crate::storage::endpoint::Endpoint>>,
    /// The concrete bound TCP API and the Apps granted access to it.
    native_api: Option<(SocketAddr, Vec<String>)>,
    /// How long a Roll waits for the App's new Instance to serve.
    roll_timeout: Duration,
    unready_restart: Duration,
    d1_migration_timeout: Duration,
    operator_max_body_bytes: usize,
    max_request_body_bytes: u64,
    registry: Registry,
    /// The identity for native Commit bindings, also used by State and storage.
    sealer: Option<Sealer>,
    apps: Mutex<BTreeMap<String, Entry>>,
    /// Every App's request metrics of the last day.
    metrics: Metrics,
    /// Stores them in the bucket and reads longer ranges back.
    saver: Saver,
    events: watch::Sender<Option<Arc<str>>>,
    events_started: AtomicBool,
    changed: Arc<tokio::sync::Notify>,
    /// Serializes ingress snapshots with their send, so an older snapshot
    /// cannot republish a port after the child's exit withdrew it.
    publishing: Mutex<()>,
    /// Held across a create's or an update's check and Registry write, so no
    /// two creates of one name both write their record, and no two changes
    /// both fit the host budget only on their own.
    app_settings: tokio::sync::Mutex<()>,
    /// Per App name, the record to restore after a Registry write that
    /// failed or was abandoned and whose restoring failed too. The name's
    /// next write restores it first, and is refused until it can.
    unrepaired: Mutex<BTreeMap<String, Record>>,
    /// Set, under the `apps` lock, once organismd starts stopping; no Instance is
    /// restarted after that.
    closing: AtomicBool,
    /// Cancels sleeping and in-flight background cleanup on shutdown.
    cleanup_stop: CancellationToken,
    /// Each workerd launch/Commit and child holds a receiver until finished.
    /// Admission and close both take the apps lock.
    workerd_tasks: watch::Sender<()>,
    /// Shared with `daemon::run`, which holds the Bucket lease back for them.
    unsettled: Arc<Unsettled>,
    /// Numbers each App incarnation as it is created, so work begun for a
    /// deleted App never applies to one created again under its name.
    created: AtomicU64,
    /// organismd's tailnet node, when it runs one.
    tailscale: Option<Arc<Tailscaled>>,
    /// Whether a Commit gives each address of its App a listener of its own,
    /// and a machine to an App that has none.
    app_machines: bool,
    /// The tailnet settings, which the tailnet policy is printed from.
    tailnet: Option<crate::config::TailscaleConfig>,
    /// Runs the Outbound filter of each App that has one.
    filters: outbound::Filters,
    /// Confines every Instance; `None` with `sandbox.mode` `none`.
    sandbox: Option<Sandbox>,
    sandbox_view: SandboxView,
    cgroup_parent: Option<PathBuf>,
    /// The config's `public` section, when Apps may have public hostnames.
    public: Option<Arc<Public>>,
    /// Receives each Instance's spans and counts its invocations.
    receivers: Receivers,
    /// The State reseal pass and its rotation report, for status.
    reseal: Option<Arc<crate::state::Reseal>>,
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
    /// The layout of the App's stored data, as recorded.
    layout: Layout,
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
    sqlite_class_keys: std::collections::BTreeSet<String>,
    /// Ephemeral per-incarnation peer authentication; never persisted or exposed.
    workerd_peer_key: Option<String>,
    secret_set: Option<crate::secrets::commit_sets::SetId>,
    /// A published workerd Instance.
    workerd: Option<Arc<WorkerdInstance>>,
    /// Reserved from unpublished slot selection through publication or reap.
    workerd_pending_port: Option<u16>,
    /// Reserved with it: every address block of that Instance.
    workerd_pending_blocks: Vec<u16>,
    /// Distinguishes a Commit Roll from an unpublished crash restore for Operator admission.
    workerd_committing: bool,
    workerd_roll: Option<(u64, Arc<WorkerdInstance>, Arc<WorkerdInstance>)>,
    /// What keeps an App in a layout organismd can't serve stopped, when that
    /// is more than the layout itself: its conversion, or why that failed.
    held: Option<String>,
    /// Why a restored App's Instance could not start; retried with the crash
    /// backoff until it does.
    start_error: Option<String>,
    /// Set while the App is stopped for a copy of a class's Durable Objects:
    /// no Instance starts and no change is taken meanwhile.
    copying: Option<copy::CopyState>,
    deletion: Deletion,
    created: u64,
    /// The generation of the App's Instance; see [`Record::generation`].
    generation: u64,
    /// The Instance's public port as the App's Registry record last named it.
    port: u16,
    /// The App's address blocks; see [`Record::address_blocks`].
    address_blocks: Vec<u16>,
    /// See [`Record::outbound_filter`].
    outbound_filter: bool,
    /// The App's Outbound filter, while an Instance holds it.
    filter: Weak<outbound::Filter>,
    /// The App's machine; see [`Record::machine`].
    machine: Option<Machine>,
    /// The Version of the App's last Commit.
    version: Option<String>,
    /// The Artifact that Commit deployed, when known.
    artifact: Option<String>,
    /// How that Commit deployed it; see [`Record::deployed`].
    deployed: Option<Deployed>,
    /// The configs already read of the Artifacts the App names, by id. An id
    /// is a content hash, so none goes stale; never the module code. Filled
    /// by [`keep_config`] alone, which bounds them for all Apps.
    configs: HashMap<String, Arc<commit::ArtifactConfig>>,
    /// How a Commit under way exposes the App once it deploys; see
    /// [`Self::exposure`].
    exposing: Option<exposure::Exposure>,
    /// Why the D1 migrations of the App's first Commit failed, which has
    /// no earlier Commit to roll back to; see [`Record::migration_error`].
    migration_error: Option<String>,
    /// The version of the App's Registry record as organismd last wrote it,
    /// which its next write must still find; `None` when unknown, such as
    /// after a restore or a failed write.
    stored: Option<UpdateVersion>,
    /// Held for the whole of a Commit or a change to the App's Instances, so
    /// none of them overlap.
    roll_lock: Arc<tokio::sync::Mutex<()>>,
    /// The App's recent Instance output, across its Instances; closed when the
    /// entry goes, so followers' streams end with the App.
    logs: Arc<AppLogs>,
    /// Writes the App's deploy history.
    deploys: Arc<deploys::Track>,
    /// Cancels the App's Operator requests. The receiver lives with the Roll hold.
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
    /// What the App stored when last measured; see [`usage`].
    storage_use: Option<StorageUse>,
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
    pub record_requests: bool,
    /// Whether deleting the App is refused; absent when it isn't.
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub protect: bool,
    pub env: BTreeMap<String, String>,
    /// What the App stored when last measured; absent until it has been.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub storage_use: Option<StorageUse>,
    /// The App's storage warning limit; absent when it has none.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub storage_warn_at_mb: Option<u64>,
    /// Whether the last measured use is above the limit; absent when it isn't.
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub storage_warning: bool,
    pub deleting: bool,
    /// Latest cleanup failure for this incarnation, not durable authority.
    pub cleanup_error: Option<String>,
    /// Estimated retry deadline in Unix milliseconds, projected from a monotonic timer.
    pub next_cleanup_retry: Option<u64>,
    /// Time left on that monotonic timer, in milliseconds.
    pub cleanup_retry_remaining_ms: Option<u64>,
    /// Why a restored App's Instance could not start, while it is retried.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub start_error: Option<String>,
    /// The copy of a class's Durable Objects that the App is stopped for.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub copying: Option<copy::CopyView>,
    /// Why rolling back a Commit cut short between its first and last
    /// deploy failed; the App's Instance starts are held while it is retried.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub rollback_error: Option<String>,
    /// Why the D1 migrations of the App's first Commit failed, which kept
    /// its new Version; cleared by the next Commit that succeeds.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub migration_error: Option<String>,
    /// The Version of the App's last Commit.
    pub version: Option<String>,
    /// The Artifact that Commit deployed; `null` when the Version was
    /// adopted from a legacy record, so organismd can't say.
    pub artifact: Option<String>,
    /// Every Worker of the App's last Commit, in deploy order, without
    /// configs; empty when nothing is recorded, as for an adopted Version.
    pub workers: Vec<WorkerView>,
    /// The generation of the newest entry known to be in the App's deploy
    /// history.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub last_deploy_generation: Option<u64>,
    /// The script of the Worker serving the Hosts naming no Worker, when
    /// the App's last Commit was one of `workers`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub default_script: Option<String>,
    /// The App's machine on the tailnet, while the App is live on an Organism
    /// that runs Tailscale.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub machine: Option<MachineView>,
    /// The public port of the App's Instance, which its Tailscale Service
    /// proxies to on loopback and an external ingress follows.
    pub port: u16,
    /// The App's Instance, then the new one starting beside it while a Roll runs.
    pub instances: Vec<InstanceView>,
    /// How many of those Instances are ready.
    pub instance_health: InstanceHealthView,
    /// A Roll in progress, or the last one, should it have failed.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub roll: Option<RollView>,
    /// The App's Outbound filter and what it refused, when it has one.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub outbound: Option<outbound::OutboundView>,
    /// Where the App's storage credentials stand; never the credentials.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub storage_credentials: Option<crate::storage::CredentialView>,
}

/// An App's Roll in its view.
#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub struct RollView {
    /// `rolling` while the new Instance starts beside the old one, which keeps
    /// serving; `failed` once the new Instance didn't serve and was stopped.
    pub state: RollState,
    /// The new Instance's generation.
    pub generation: u64,
    /// How far the two Instances overcommit the host's memory budget while
    /// both run: the old Instance's share, which the new one also takes.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub overcommit_mb: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub enum RollState {
    Rolling,
}

/// What organismd itself sees of an Instance.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
pub enum InstanceHealth {
    /// Running, and the last `GET /ready` probe succeeded.
    #[serde(rename = "ready")]
    Ready,
    /// Running, `GET /ready` not yet probed.
    #[serde(rename = "starting")]
    Starting,
    #[serde(rename = "not ready")]
    NotReady,
    /// Exited; a restart waits out its backoff.
    #[serde(rename = "backoff")]
    Backoff,
    #[serde(rename = "exited")]
    Exited,
}

/// How many of an App's Instances are ready.
#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub struct InstanceHealthView {
    pub ready: usize,
    pub total: usize,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub struct InstanceView {
    pub name: String,
    pub id: String,
    /// The Instance's generation, which names it and its Slot.
    pub generation: u64,
    pub pid: u32,
    pub public_port: u16,
    pub running: bool,
    /// Whether organismd's last `GET /ready` probe (every second) succeeded.
    pub ready: bool,
    pub health: InstanceHealth,
    /// The Version of the App Config the Instance serves.
    pub version: String,
    pub exit_code: Option<i32>,
    pub error: Option<String>,
    /// How often organismd restarted the Instance after it exited on its own.
    pub restarts: u32,
    /// The Instance's Ceiling; `null` under `limits.mode none`.
    pub memory_mb: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub exit_reason: Option<&'static str>,
    /// Cgroup memory, OOM kills and CPU; `null` under `limits.mode none`.
    pub cgroup: Option<CgroupStats>,
    /// How long the Instance has been running; `None` once it exited.
    pub uptime_seconds: Option<u64>,
    /// Set while organismd waits out a backoff before restarting the Instance.
    pub backoff: Option<BackoffView>,
    /// Whether the Instance runs in its own Landlock domain.
    pub sandboxed: bool,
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
        storage: StorageAccess,
        bucket: Bucket,
        bucket_name: String,
        data_dir: PathBuf,
        budget: Budget,
        registry: Registry,
        sealer: Option<Sealer>,
    ) -> Self {
        let metrics = Metrics::default();
        let saver = Saver::new(bucket.clone(), metrics.clone(), save_interval());
        Self {
            saver,
            storage,
            bucket,
            bucket_name,
            organism_id: String::new(),
            data_dir,
            budget,
            port_range: PortRange::default(),
            reserved: Vec::new(),
            endpoint: None,
            native_api: None,
            roll_timeout: Duration::from_secs(120),
            unready_restart: Duration::from_secs(30),
            d1_migration_timeout: Duration::from_secs(
                crate::config::D1Config::default().migration_timeout_seconds,
            ),
            operator_max_body_bytes: crate::config::OperatorConfig::default().max_body_bytes,
            max_request_body_bytes: crate::config::MAX_REQUEST_BODY_BYTES,
            registry,
            sealer,
            apps: Mutex::new(BTreeMap::new()),
            metrics: metrics.clone(),
            events: watch::channel(None).0,
            events_started: AtomicBool::new(false),
            changed: Arc::new(tokio::sync::Notify::new()),
            app_settings: tokio::sync::Mutex::new(()),
            unrepaired: Mutex::default(),
            closing: AtomicBool::new(false),
            workerd_tasks: watch::Sender::new(()),
            publishing: Mutex::new(()),
            cleanup_stop: CancellationToken::new(),
            unsettled: Arc::default(),
            created: AtomicU64::new(0),
            tailscale: None,
            app_machines: false,
            tailnet: None,
            filters: outbound::Filters::default(),
            sandbox: None,
            sandbox_view: SandboxView {
                mode: SandboxMode::None,
                abi: None,
            },
            cgroup_parent: None,
            public: None,
            reseal: None,
            receivers: Receivers::new(Arc::new(metrics)),
        }
    }

    /// Remembers in `unsettled` the Apps whose conversion may still have a
    /// request under way.
    pub fn with_unsettled(mut self, unsettled: Arc<Unsettled>) -> Self {
        self.unsettled = unsettled;
        self
    }

    /// Picks every App's block of ports from `range`.
    pub fn with_port_range(mut self, range: PortRange) -> Self {
        self.port_range = range;
        self
    }

    pub fn with_storage_endpoint(
        mut self,
        endpoint: Arc<crate::storage::endpoint::Endpoint>,
    ) -> Self {
        self.endpoint = Some(endpoint);
        self
    }

    /// Never gives an App a block holding one of `ports`, organismd's own
    /// listeners and its loopback storage endpoint.
    pub fn with_reserved_ports(mut self, ports: Vec<u16>) -> Self {
        self.reserved = ports;
        self
    }

    /// Shares the authenticated TCP listener with the named native Apps only.
    pub(crate) fn with_native_api(mut self, bound: Option<SocketAddr>, apps: Vec<String>) -> Self {
        // A wildcard is a listening policy, not a destination. Never infer
        // loopback (or another local address) from it.
        self.native_api = bound
            .filter(|addr| addr.port() != 0 && !addr.ip().to_canonical().is_unspecified())
            .map(|addr| (addr, apps));
        self
    }

    fn native_api_for(&self, app: &str) -> Option<SocketAddr> {
        let (address, apps) = self.native_api.as_ref()?;
        apps.iter().any(|name| name == app).then_some(*address)
    }

    /// Sets the D1 migration timeout and the Operator body cap.
    pub fn with_operator(mut self, migration_timeout: Duration, max_body_bytes: usize) -> Self {
        self.d1_migration_timeout = migration_timeout;
        self.operator_max_body_bytes = max_body_bytes;
        self
    }

    pub(crate) fn data_dir(&self) -> &std::path::Path {
        &self.data_dir
    }

    pub(crate) fn operator_max_body_bytes(&self) -> usize {
        self.operator_max_body_bytes
    }

    /// Gives a Roll's new Instance `timeout` to serve.
    pub fn with_roll_timeout(mut self, timeout: Duration) -> Self {
        self.roll_timeout = timeout;
        self
    }

    /// Kills and restarts a published Instance that fails its readiness
    /// probe for `after`.
    pub fn with_unready_restart(mut self, after: Duration) -> Self {
        self.unready_restart = after;
        self
    }

    pub fn with_max_request_body_bytes(mut self, bytes: u64) -> Self {
        self.max_request_body_bytes = bytes;
        self
    }

    pub fn with_cgroup_parent(mut self, parent: Option<PathBuf>) -> Self {
        self.cgroup_parent = parent;
        self
    }

    /// Reports `id` as the Organism's id.
    pub fn with_organism_id(mut self, id: String) -> Self {
        self.organism_id = id;
        self
    }

    /// Confines every Instance in its own Landlock domain, and reports `view`
    /// in status.
    pub fn with_sandbox(mut self, sandbox: Option<Sandbox>, view: SandboxView) -> Self {
        self.sandbox = sandbox;
        self.sandbox_view = view;
        self
    }

    /// What an Instance of App `app` (incarnation `created`) about to start
    /// needs that takes time, so it's had before the `apps` lock is taken:
    /// the App's storage credentials, issued, proved and stored unless they
    /// were already, and a fresh
    /// base ruleset, which takes tens of thousands of syscalls (`None` when
    /// Instances run unconfined).
    async fn instance_base(
        &self,
        app: &str,
        created: u64,
        filtered: bool,
    ) -> anyhow::Result<Option<BaseRuleset>> {
        self.storage.credentials().ensure(app, created).await?;
        match &self.sandbox {
            Some(sandbox) => sandbox.prepare(filtered).await.map(Some),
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

    /// Keeps the tailnet settings for [`Supervisor::tailnet_policy`].
    pub fn with_tailnet(mut self, tailnet: Option<crate::config::TailscaleConfig>) -> Self {
        self.tailnet = tailnet;
        self
    }

    /// Gives each address of an App a listener of its own from its next
    /// Commit on (`tailscale.appMachines`), or takes them back at it, and
    /// each App a machine for good from its next Commit on.
    pub fn with_app_machines(mut self, app_machines: bool) -> Self {
        self.app_machines = app_machines;
        self
    }

    /// Runs the Apps' Outbound filters as `filters` says.
    pub fn with_filters(mut self, filters: outbound::Filters) -> Self {
        self.filters = filters;
        self
    }

    /// Reports the State reseal pass and its rotation report in status.
    pub fn with_state_reseal(mut self, reseal: Arc<crate::state::Reseal>) -> Self {
        self.reseal = Some(reseal);
        self
    }

    /// Lets Apps ask for a public hostname under the endpoint's domains,
    /// and routes each to its Instance through it.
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
        let machine = view.machine.take();
        if let Some(tailscale) = tailscale {
            let mut machine =
                machine.map(|machine| tailscale.machine_view(&view.name, &machine.name));
            let mut addressed = false;
            for worker in &mut view.workers {
                if let Some(service) = &mut worker.service {
                    service.service = Some(match &machine {
                        Some(machine) if worker.role == WorkerRole::Primary => {
                            addressed = true;
                            machine.as_service()
                        }
                        _ => tailscale.service(&worker.script),
                    });
                }
            }
            if let Some(machine) = &mut machine
                && !addressed
            {
                machine.url = None;
            }
            view.machine = machine;
        }
        view.storage_credentials = Some(self.storage.credentials().app_view(&view.name));
        view
    }

    /// Records the App and reserves a port block without starting a child.
    /// Refused when its limits don't fit the host budget. A create that
    /// presents a Stack lease is refused unless it is live, and makes its
    /// stack and stage the App's managers.
    pub async fn create(
        self: &Arc<Self>,
        app: App,
        authority: Authority,
    ) -> Result<AppView, Error> {
        let app = app.validated().map_err(Error::Invalid)?;
        self.check_tailscale(&app)?;
        let _changing = self.app_settings.lock().await;
        self.refuse_while_closing()?;
        // The App's block of ports is picked before the record is written,
        // so the record names it, by its first Instance's public port, from the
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
            layout: Layout::of(crate::workerd::layout()),
            managed_by: authority.managed_by().cloned(),
            previous_owner: None,
            class_keys: crate::app_config::ClassKeys::default(),
            sqlite_class_keys: Default::default(),
            secret_set: None,
            version: None,
            artifact: None,
            deployed: None,
            migration_error: None,
            created: self.next_created(),
            generation: 0,
            port,
            address_blocks: Vec::new(),
            outbound_filter: false,
            machine: None,
            copying: None,
            deleting: false,
            deleted: false,
            nonce: String::new(),
            stored: None,
        };
        // Repair a pending write before reading the previous record, so a
        // refused create that landed late is never used as its own fallback.
        // Keep a prior deleted record intact; a fresh create has nothing to
        // clean up, so its fallback is already marked deleted.
        self.finish_repair(&name).await?;
        let existing = self.registry.get(&name).await.map_err(Error::Internal)?;
        let fallback = create_fallback(&record, existing)?;
        // Creating an App is record-only. No runtime credentials, listener,
        // process or exposure exists until its first valid Commit.
        let stored = match self.write_record(&record, &authority, fallback).await {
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

    /// Revokes the storage credentials under the name of a create that
    /// failed. The create itself issues none (they are issued at an
    /// Instance's first launch), so this clears only a key an earlier
    /// incarnation of the name left unrevoked, which a failed delete may
    /// have; kept for that, since no other path revokes it before the name's
    /// next create or delete. Should it fail too, they revoke it then.
    async fn revoke_unused(&self, name: &str) {
        if let Err(error) = self.storage.credentials().revoke(name).await {
            eprintln!("organismd: App {name} failed to start, and {error:#}");
        }
    }

    /// Starts the Instances of every App the Registry holds, then leaves the
    /// delete of every App whose record is a tombstone to finish in the
    /// background, since a slow store can hold one up for minutes. An App that
    /// fails to start is reported and skipped; it stays in the Registry. Stops
    /// once the Bucket lease's fence fires.
    pub async fn restore(self: &Arc<Self>, mut records: Vec<Record>) {
        // New Apps number above every restored one, deleted ones included,
        // so no incarnation number is ever reused.
        if let Some(newest) = records.iter().map(|record| record.created).max() {
            self.created.fetch_max(newest + 1, Ordering::SeqCst);
        }
        records.retain(|record| !record.deleted);
        // Before any Instance starts, and so before anything is counted that
        // could be saved over what is stored.
        for record in records.iter().filter(|record| !record.deleting) {
            self.saver.register(&record.app.name, record.created);
            self.metrics.track(&record.app.name, record.created);
        }
        let saver = self.saver.clone();
        let stopping = self.cleanup_stop.clone();
        tokio::spawn(saver.run(stopping, self.registry.fence().clone()));
        self.spawn_storage_use();
        self.filters.sweep();
        // Every live App is tracked before any Instance starts, so each Instance's
        // share of the host counts every App.
        let mut unconverted = Vec::new();
        let mut copied = Vec::new();
        {
            let mut apps = self.apps.lock().unwrap();
            for record in &records {
                let mut entry = Entry::new(record.clone());
                if let Some(waiting) = self.awaits_conversion(&mut entry) {
                    unconverted.push(waiting);
                } else if let Some(reason) = entry.refusal() {
                    eprintln!("organismd: {reason}");
                    // A tombstone's cleanup waits for an organismd that
                    // knows the layout.
                    if record.deleting {
                        entry.cleanup_error = Some(reason);
                    }
                } else {
                    self.check_deploys(record, &entry.deploys);
                    copied.extend(self.awaits_copier(&entry));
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
        // Before any Instance starts, so none moves to a port a machine may
        // still lead to.
        {
            let _publishing = self.publishing.lock().unwrap();
            self.publish_machines();
        }
        self.convert_apps(unconverted);
        self.finish_copies(copied);
        let (unfinished, live): (Vec<_>, Vec<_>) =
            records.into_iter().partition(|record| record.deleting);
        for record in live {
            if self.registry.fence().is_cancelled() {
                return;
            }
            // Refused, or started by its conversion.
            if layout_refusal(&record.app.name, record.layout).is_some() {
                continue;
            }
            let name = record.app.name.clone();
            // Never guess that a legacy record was migrated, and never start
            // a legacy runtime's record through workerd.
            if !record.is_workerd() {
                let error = legacy_refusal(&name);
                eprintln!("organismd: {error}; not starting it");
                if let Some(entry) = self.apps.lock().unwrap().get_mut(&name) {
                    entry.start_error = Some(error);
                }
                continue;
            }
            // Started once its copy is finished.
            if record.copying.is_some() {
                continue;
            }
            if record.deployed.is_some() {
                self.restore_workerd(name, record.created).await;
            }
        }
        self.publish_services();
        for record in unfinished {
            if !record.layout.known(crate::workerd::layout()) {
                continue;
            }
            // The generation a restored App's entry starts at.
            self.retry_cleanup(record.app.name, record.created, 0, Instant::now());
        }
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
        authority: &Authority,
        fallback: Record,
    ) -> Result<UpdateVersion, Error> {
        self.write_record_while(record, authority, fallback, std::future::pending())
            .await
    }

    /// An unpublished Instance exiting revokes permission to publish its Config.
    /// If its PUT has already started, repair conditionally just like lease loss.
    async fn write_record_while(
        &self,
        record: &Record,
        authority: &Authority,
        fallback: Record,
        abort: impl Future<Output = Error>,
    ) -> Result<UpdateVersion, Error> {
        let name = &record.app.name;
        // Refused before anything is sent, there is nothing to repair.
        authority.check().await?;
        self.finish_repair(name).await?;
        let stored =
            (self.apps.lock().unwrap().get_mut(name)).and_then(|entry| entry.stored.take());
        let previous = stored.clone();
        let what = format!("the Registry record of App {name} was written");
        let put = authority.fence(&what, async {
            (self.registry.put(record, stored).await).map_err(|error| match crate::bucket::lost_race(&error) {
                true => Error::Conflict(format!(
                    "the Registry record of App {name} changed while it was being written; try again"
                )),
                false => Error::Internal(error),
            })
        });
        let written = tokio::select! {
            biased;
            refused = abort => Err(refused),
            written = put => written,
        };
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
                        match authority
                            .fence(&what, async {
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
            if written.is_ok() && entry.created == record.created && !record.is_workerd() {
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

    /// The App's recent Instance output, for a principal confined to `scope`
    /// when it is a deploy token's.
    pub fn logs_for(&self, name: &str, scope: Option<&Scope>) -> Result<Arc<AppLogs>, Error> {
        let apps = self.apps.lock().unwrap();
        let entry = apps.get(name).ok_or_else(|| not_found(name))?;
        access::reach_app(scope, name, entry.managed_by.as_ref())?;
        Ok(entry.logs.clone())
    }

    /// Send Serve and Pingap the same acknowledged snapshot. Serialize the
    /// snapshot and sends so no exit can lose its subsequent withdrawal.
    pub(crate) fn publish_services(&self) {
        let _publishing = self.publishing.lock().unwrap();
        if self.bucket.fence().is_cancelled() || (self.public.is_none() && self.tailscale.is_none())
        {
            return;
        }
        let public_config = self.public.as_ref().map(|public| public.config());
        let mut routes = crate::public::Routes::new();
        let mut services = crate::tailscale::Apps::new();
        {
            let apps = self.apps.lock().unwrap();
            for (name, entry) in apps.iter().filter(|(_, entry)| entry.can_publish()) {
                let exposure = entry.exposure(public_config);
                let port = entry.public_port();
                let draining = entry.deletion == Deletion::Active;
                // Pingap withdraws a down Instance's routes; its Services stay
                // advertised, so a crash never redefines or deletes one.
                let up = entry
                    .workerd
                    .as_ref()
                    .is_some_and(|instance| instance.running());
                if up && !exposure.hostnames.is_empty() {
                    routes.insert(
                        name.clone(),
                        Route {
                            hostnames: exposure.hostnames,
                            port,
                            draining,
                        },
                    );
                }
                if self.tailscale.is_some() {
                    services.insert(
                        name.clone(),
                        AppService {
                            services: entry.served(exposure.services),
                            draining,
                        },
                    );
                }
            }
        }
        if let Some(public) = &self.public {
            public.set_routes(routes);
        }
        if let Some(tailscale) = &self.tailscale {
            tailscale.set_services(services);
        }
        self.publish_machines();
    }

    /// Hands the Tailscale node each App's machine, which lives as its App
    /// does, whether or not an Instance runs. Hold `publishing`.
    fn publish_machines(&self) {
        let Some(tailscale) = &self.tailscale else {
            return;
        };
        let machines = (self.apps.lock().unwrap().iter())
            .filter_map(|(name, entry)| Some((name.clone(), entry.app_machine()?)))
            .collect();
        tailscale.set_machines(machines);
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

    /// Cancels and waits for the App's Operator requests, marks the App deleted in
    /// the Registry, drains its Instances, then deletes its data directories,
    /// Prefix, and record. A Commit in progress finishes first, so nothing is
    /// removed while the Commit writes; marking the App deleting refuses
    /// new Commits and operator commands, and ends the running Commit's wait
    /// for its Instances. A delete that presents a Stack lease is refused unless
    /// the lease is live and its stack and stage manage the App, checked
    /// before the App is marked deleting and again once the Commit ends.
    pub async fn delete(self: &Arc<Self>, name: &str, authority: Authority) -> Result<(), Error> {
        // The daemon owns the operation once it starts. Dropping the HTTP
        // request must not abandon an Active App after its durable tombstone
        // was written (or leave an ambiguous tombstone write unrepaired).
        tokio::spawn(self.prepare_delete(name, authority)?)
            .await
            .map_err(|error| Error::Internal(error.into()))?
    }

    /// Captures the addressed App before the owned task can be scheduled.
    /// This is synchronous: the returned future may not run until the name
    /// has been reused, so it must carry the original incarnation with it.
    fn prepare_delete(
        self: &Arc<Self>,
        name: &str,
        authority: Authority,
    ) -> Result<impl std::future::Future<Output = Result<(), Error>> + Send + 'static, Error> {
        let created = delete_target(&self.apps.lock().unwrap(), name)?;
        let supervisor = self.clone();
        let name = name.to_string();
        Ok(async move {
            supervisor
                .delete_incarnation(&name, authority, created, None)
                .await
        })
    }

    async fn delete_incarnation(
        self: &Arc<Self>,
        name: &str,
        authority: Authority,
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
        authority.check_for(name, managed_by.as_ref()).await?;
        let (commit, operators, pending, uncertain) = {
            let mut apps = self.apps.lock().unwrap();
            self.refuse_while_closing()?;
            let entry = apps.get_mut(name).ok_or_else(|| not_found(name))?;
            // The App checked above, not one created again under its name
            // meanwhile; once it is deleting, no other can take its name.
            check_incarnation(name, created, entry.created)?;
            if let Some(reason) = entry.refusal() {
                return Err(Error::Conflict(reason));
            }
            // Emptying the Prefix would leave what a live Instance writes.
            if let Some(reason) = entry.copying.as_ref().and_then(|copy| copy.held.clone()) {
                return Err(Error::Conflict(reason));
            }
            if entry.deletion == Deletion::Active {
                return Err(Error::Conflict(format!(
                    "App {name} is already being deleted"
                )));
            }
            // Only a delete that hasn't begun: one that has goes on.
            if entry.app.protect && entry.deletion == Deletion::Live {
                return Err(Error::Conflict(format!(
                    "App {name} is protected from deletion; turn protection off with `organismctl app update {name} --protect off`"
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
                entry.roll_lock.clone(),
                entry.operators.clone(),
                pending,
                uncertain,
            )
        };
        self.changed.notify_one();
        self.publish_services();
        let (_commit, ()) = tokio::join!(commit.lock(), operators.closed());
        self.refuse_held_delete(name)?;
        // Read after the Commit ends: no Instance is replaced once deleting is set.
        let Some((record, workerd)) = self.apps.lock().unwrap().get(name).map(|entry| {
            let mut record = entry.record();
            record.deleting = pending;
            (record, entry.workerd.clone())
        }) else {
            return Err(not_found(name));
        };
        let drain = || async {
            if let Some(instance) = &workerd {
                instance.stop_for_good().await;
            }
        };
        // First, so a daemon that dies part-way finishes the delete when it
        // restarts rather than restoring the App against a partial Prefix.
        let tombstone = Record {
            deleting: true,
            copying: None,
            ..record.clone()
        };
        // A retry already has a durable tombstone: never write a live
        // fallback over it. Both paths recheck authority after the Commit
        // lock wait, before cleanup can destroy anything.
        let marked = async {
            authority.check_for(name, managed_by.as_ref()).await?;
            if !pending {
                // An earlier tombstone write may have landed without its
                // answer. First complete any pending repair, then write a
                // tombstone without a live fallback. The pending repair may
                // also belong to a prior live change that never finished.
                if uncertain {
                    authority
                        .fence("the delete tombstone was repaired", async {
                            self.finish_repair(name).await
                        })
                        .await?;
                }
                let fallback = if uncertain { tombstone.clone() } else { record };
                self.write_record(&tombstone, &authority, fallback).await?;
            }
            Ok::<(), Error>(())
        }
        .await;
        if let Err(error) = marked {
            if pending {
                self.schedule_cleanup(name, created, &error);
            } else {
                let landed = uncertain || self.unrepaired.lock().unwrap().contains_key(name);
                // A tombstone may have landed. Stop the Instances, which turn
                // new requests away while they drain, and keep the delete
                // active until they have stopped so a retry cannot overlap
                // their drain.
                if landed {
                    drain().await;
                }
                if let Some(entry) = self.apps.lock().unwrap().get_mut(name) {
                    if landed {
                        entry.deletion = Deletion::Uncertain;
                        entry.configs.clear();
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
        // The tombstone carries no mark, and the delete ends what it held.
        if let Some(entry) = self.apps.lock().unwrap().get_mut(name) {
            entry.copying = None;
            entry.configs.clear();
        }
        // The Instance goes and the Prefix with it, so there is no one to hand
        // ownership to. Its service stays advertised and keeps proxying to
        // the Instance while it finishes the requests it accepted and turns new
        // ones away with a 503, and is cleared only once it has stopped, by
        // `finish_delete`.
        drain().await;
        // A tombstone can commit just before the lease is lost, including
        // during the Instance drain. Keep it delete-only for another authorized
        // DELETE rather than removing the Prefix under a stale lease.
        // Once pending, the stopped Instance's service no longer drains.
        if let Err(error) = authority.check_for(name, managed_by.as_ref()).await {
            self.schedule_cleanup(name, created, &error);
            self.publish_services();
            return Err(error);
        }

        if let Err(error) = self.finish_delete(&tombstone).await {
            // The Instances are stopped; a retried delete finishes the job.
            self.schedule_cleanup(name, created, &error);
            self.publish_services();
            return Err(error);
        }
        self.apps.lock().unwrap().remove(name);
        self.changed.notify_one();
        self.publish_services();
        // The App is gone either way; the answer says whether the deploy
        // that asked still held its lease.
        let done = format!("App {name} was deleted");
        (authority.check().await).map_err(|refused| refused.after(&done, "delete"))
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
            let delay = entry.retry.delay(Duration::ZERO);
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
        self.retry_cleanup(name.to_string(), created, generation, deadline);
    }

    /// Finishes the App's delete at `deadline`, unless another DELETE or a
    /// later failure has moved its cleanup on from `generation` by then.
    fn retry_cleanup(
        self: &Arc<Self>,
        name: String,
        created: u64,
        generation: u64,
        deadline: Instant,
    ) {
        let supervisor = self.clone();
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
                deleted = supervisor.delete_incarnation(&name, Authority::default(), created, Some(generation)) => {
                    if deleted.is_ok() {
                        println!("organismd: finished deleting App {name}");
                    }
                }
            }
        });
    }

    /// Deletes a stopped App's data directories, Prefix, secrets and
    /// Tailscale Service, and, last, marks its record deleted, so an interrupted delete
    /// leaves an App to delete again rather than an orphaned Prefix or
    /// secret. The record itself stays (see [`Record::deleted`]).
    async fn finish_delete(&self, tombstone: &Record) -> Result<(), Error> {
        let name = &tombstone.app.name;
        let cleared = async {
            remove_app_dir(&self.app_dir(name))?;
            let credentials = self.storage.credentials();
            // Before the Prefix is emptied, and until the store refuses the
            // App's key, so nothing written with it stays for the next App of
            // this name; its Instances have stopped by now. organismd empties
            // it with its own credentials, so a retry can still finish.
            let revoked = credentials.revoke_for_delete(name, tombstone.created);
            lease::guard(self.registry.fence(), revoked).await?;
            (credentials.delete_prefix(name, &self.bucket).await)
                .with_context(|| format!("delete Prefix {name}"))?;
            let removed = credentials.remove_bucket(name, &self.bucket);
            lease::guard(self.registry.fence(), removed).await?;
            secrets::delete_app_sets(&self.bucket, name).await?;
            self.delete_deploys(name).await?;
            self.metrics.remove(name, tombstone.created);
            (self.saver.delete(name, tombstone.created).await)
                .with_context(|| format!("delete App {name}'s metrics"))?;
            // The App is no longer live, so the tailnet node has stopped
            // taking its service up; only the lease holder changes it.
            if let Some(tailscale) = &self.tailscale {
                // The App's own Services, and its Workers' since a Commit
                // of `workers`.
                let mut labels: Vec<String> =
                    tombstone.app.service_labels().map(str::to_string).collect();
                let exposure = exposure::Exposure::of(
                    &tombstone.app,
                    tombstone.deployed.as_ref(),
                    tombstone.machine.as_ref(),
                    None,
                );
                // The machine's name too: a conversion cut short may have left
                // the Service that had it defined.
                for label in exposure.names() {
                    if !labels.iter().any(|known| known == label) {
                        labels.push(label.to_string());
                    }
                }
                let removed = tailscale.remove_services(name, &labels);
                lease::guard(self.registry.fence(), removed).await?;
            }
            if let Some(machine) = &tombstone.machine {
                let dir = self.app_dir(name);
                if let Some(tailscale) = &self.tailscale {
                    let left = tailscale.remove_machine(name, &machine.name, tombstone.created);
                    lease::guard(self.registry.fence(), left).await?;
                } else if machine_state_dir(&dir).exists()
                    || Copies::exists(&self.bucket, name, tombstone.created).await?
                {
                    anyhow::bail!(
                        "App {name}'s machine {} can't be logged out of the tailnet without the config's tailscale section; restore it, or remove the machine from the tailnet and then {} and the bucket's {}",
                        machine.name,
                        machine_state_dir(&dir).display(),
                        Copies::key(name, tombstone.created)
                    );
                }
                // What held the machine's state is empty now.
                remove_app_dir(&dir)?;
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
            // Nothing is stored under the name any more, and an organismd that
            // knows no layout, address block, Outbound filter, machine or copy
            // must be able to read the record to reuse it.
            layout: Default::default(),
            address_blocks: Vec::new(),
            outbound_filter: false,
            machine: None,
            copying: None,
            ..tombstone.clone()
        };
        self.write_record(&deleted, &Authority::default(), tombstone.clone())
            .await
            .map(|_| ())
    }

    /// Runs `read` on the App's entry, failing when the App doesn't exist or
    /// is being deleted.
    fn live_entry<T>(&self, name: &str, read: impl FnOnce(&mut Entry) -> T) -> Result<T, Error> {
        let mut apps = self.apps.lock().unwrap();
        Ok(read(live_in_mut(&mut apps, name)?))
    }

    /// Saves what was counted and not yet stored, once the Instances have
    /// stopped, within [`saver::STOP_BUDGET`].
    pub async fn save_metrics(&self) {
        let began = Instant::now();
        // What the Instances sent before they stopped is counted first. A
        // connection that stalls is not waited for.
        if tokio::time::timeout(DRAIN_BUDGET, self.receivers.drained())
            .await
            .is_err()
        {
            eprintln!("organismd: stopping before all batches were counted");
        }
        let left = saver::STOP_BUDGET.saturating_sub(began.elapsed());
        self.saver.save_all(left).await;
    }

    /// Waits for every Instance task to drain. Apps and their Prefixes are kept.
    pub async fn shutdown(&self) {
        self.close();
        self.workerd_tasks.closed().await;
        self.filters.stop().await;
    }

    /// Kills every Instance of every App at once, with no drain, for when
    /// organismd no longer owns the bucket and must stop writing to it.
    pub async fn kill(&self) {
        self.close();
        // Operator sessions release their Roll holds when the Instances are fenced.
        let operators = self.cancel_operators();
        tokio::join!(
            futures::future::join_all(operators.iter().map(|operators| operators.closed())),
            self.workerd_tasks.closed(),
            self.filters.stop(),
        );
    }

    /// Cancels every App's Operator requests and returns their senders
    /// so the caller can wait for all sessions to release their holds.
    fn cancel_operators(&self) -> Vec<watch::Sender<bool>> {
        let apps = self.apps.lock().unwrap();
        apps.values()
            .map(|entry| {
                entry.operators.send_replace(true);
                entry.operators.clone()
            })
            .collect()
    }

    /// Stops organismd from starting any Instance.
    fn close(&self) {
        let _apps = self.apps.lock().unwrap();
        self.closing.store(true, Ordering::SeqCst);
        self.cleanup_stop.cancel();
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

    /// The bucket credentials App `app` was issued, which every workerd
    /// process of its Fleet holds.
    fn app_credentials(&self, app: &str) -> anyhow::Result<crate::config::Credentials> {
        self.storage
            .credentials()
            .get(app)
            .with_context(|| format!("App {app} has no storage credentials issued yet"))
    }

    /// The App's Fleet: `<bucket>/<prefix>`, in the App's
    /// own bucket when it has one.
    fn fleet_bucket(&self, app: &str) -> String {
        let bucket = self.storage.credentials().bucket(app);
        format!("{}/{app}", bucket.as_deref().unwrap_or(&self.bucket_name))
    }

    fn app_dir(&self, app: &str) -> PathBuf {
        self.data_dir.join("apps").join(app)
    }

    /// The data directory of the App's Instance at `generation`.
    fn instance_dir(&self, app: &str, generation: u64) -> PathBuf {
        self.app_dir(app).join("nodes").join(generation.to_string())
    }

    /// The directory of that Instance's credentials file, which organismd
    /// writes for as long as the Instance runs: outside its data directory,
    /// where the Instance could swap it for a symlink.
    fn credentials_dir(&self, app: &str, generation: u64) -> PathBuf {
        self.app_dir(app)
            .join("credentials")
            .join(generation.to_string())
    }

    /// Removes what the App's Instance at `generation`, which no longer runs,
    /// left on disk. Its state is in the bucket.
    fn remove_generation(&self, app: &str, generation: u64) -> anyhow::Result<()> {
        let app_dir = self.app_dir(app);
        for dir in [
            &app_dir,
            &app_dir.join("nodes"),
            &app_dir.join("credentials"),
        ] {
            reopen(dir).with_context(|| format!("reopen {}", dir.display()))?;
        }
        remove_dir(&self.instance_dir(app, generation))?;
        remove_dir(&self.credentials_dir(app, generation))
    }

    /// Removes what every generation of the App but `kept` left on disk, as
    /// a Roll cut short by a crash does. The caller holds the App's Roll
    /// lock, so none of them runs.
    fn remove_other_generations(&self, app: &str, kept: u64) -> anyhow::Result<()> {
        for kind in ["nodes", "credentials"] {
            let dir = self.app_dir(app).join(kind);
            let entries = match std::fs::read_dir(&dir) {
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => continue,
                entries => entries.with_context(|| format!("list {}", dir.display()))?,
            };
            for entry in entries {
                let name = entry?.file_name();
                if let Some(generation) = name.to_str().and_then(|name| name.parse().ok())
                    && generation != kept
                {
                    self.remove_generation(app, generation)?;
                }
            }
        }
        Ok(())
    }

    /// The public and operator ports of App `app`'s Instance of `generation`:
    /// its slot of the block `placement` names, while the range still holds
    /// that block, no other App's Instance or record holds it, no reserved port
    /// is in it, and nothing else is bound to the slot's ports. Else, as
    /// `placement` allows, its slot of the next free block after it. An App
    /// stays in its block while the block's other slot is taken.
    fn instance_ports(
        &self,
        apps: &BTreeMap<String, Entry>,
        app: &str,
        generation: u64,
        placement: Placement,
    ) -> anyhow::Result<(SocketAddr, SocketAddr)> {
        let taken = self.allocated_blocks(apps, app);
        let (Placement::Keep(port) | Placement::Stay(port)) = placement;
        let block = self.port_range.block_of(port);
        let kept = block
            .filter(|block| self.usable(*block, &taken))
            .and_then(|block| free_slot(slot(block, generation)));
        if let Some(ports) = kept {
            return Ok(ports);
        }
        if let Placement::Stay(_) = placement {
            let slot = block.map_or(port, |block| slot(block, generation));
            return Err(SlotTaken::Public(slot).into());
        }
        let after = block.map_or(port, |block| block.wrapping_add(BLOCK_PORTS));
        let taken = &taken | &self.own_blocks(apps, app);
        self.free_block(&taken, after, block, generation)
    }

    /// The address blocks of App `app`'s Instance of `generation` with
    /// `addresses` addresses, whose public port is `public`: those
    /// `recorded`, in order, each replaced alone by the next free block when
    /// it can't be used, and further ones as needed. None is a block the App
    /// already holds for something else. A recorded block can't be used
    /// either while Serve still leads a port of the slot to another Worker
    /// than the one of `addresses` that would listen there; an Instance
    /// starting again as itself keeps its ports, since Serve leads them to the
    /// same Workers. While a Roll runs (`rolling`) a recorded block is never
    /// replaced, since the old Instance is in it, but the start is refused.
    fn address_blocks(
        &self,
        apps: &BTreeMap<String, Entry>,
        app: &str,
        generation: u64,
        public: u16,
        addresses: &[&str],
        (recorded, rolling): (&[u16], bool),
    ) -> anyhow::Result<Vec<u16>> {
        let others = self.allocated_blocks(apps, app);
        let port_block = self.port_range.block_of(public);
        let mut held = self.own_blocks(apps, app);
        held.extend(port_block);
        let mut blocks: Vec<u16> = Vec::new();
        for (index, scripts) in addresses.chunks(ADDRESSES_PER_BLOCK).enumerate() {
            let recorded = recorded.get(index).copied();
            let block = recorded.and_then(|port| self.port_range.block_of(port));
            let mut kept = block.filter(|block| {
                self.usable(*block, &others)
                    // A `portRange` with another `first` moves the blocks.
                    && Some(*block) != port_block
                    && !blocks.contains(block)
                    && free_slot(slot(*block, generation)).is_some()
            });
            if let Some(block) = kept
                && self.leads_another(scripts, block, generation)
            {
                if rolling {
                    return Err(SlotTaken::Proxied(slot(block, generation)).into());
                }
                kept = None;
            }
            let block = match (kept, recorded) {
                (Some(block), _) => block,
                (None, Some(port)) if rolling => {
                    let slot = slot(block.unwrap_or(port), generation);
                    return Err(SlotTaken::Address(slot).into());
                }
                (None, _) => {
                    let after = block.or(blocks.last().copied()).or(port_block);
                    let after = after.map_or(public, |block| block.wrapping_add(BLOCK_PORTS));
                    let (free, _) = self.free_block(&(&others | &held), after, None, generation)?;
                    (self.port_range.block_of(free.port())).expect("a block of portRange")
                }
            };
            held.insert(block);
            blocks.push(block);
        }
        Ok(blocks)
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
    /// holding `start` on, other than `skip`, with nothing bound to any port
    /// of either slot: with the other one taken, every Roll that needs it
    /// would fail. None while a machine may lead to a port nobody knows: it
    /// could be in any of them.
    fn free_block(
        &self,
        taken: &HashSet<u16>,
        start: u16,
        skip: Option<u16>,
        generation: u64,
    ) -> anyhow::Result<(SocketAddr, SocketAddr)> {
        if (self.tailscale.as_ref()).is_some_and(|tailscale| tailscale.proxies_unlisted()) {
            return Err(PortsUnknown.into());
        }
        self.port_range
            .blocks_from(start)
            .filter(|block| Some(*block) != skip && self.usable(*block, taken))
            .find_map(|block| {
                free_slot(slot(block, generation + 1))?;
                free_slot(slot(block, generation))
            })
            .ok_or_else(|| PortsExhausted(self.port_range).into())
    }

    /// Whether `block` is free of other Apps and of reserved ports.
    fn usable(&self, block: u16, taken: &HashSet<u16>) -> bool {
        !taken.contains(&block)
            && !(self.reserved.iter()).any(|port| self.port_range.block_of(*port) == Some(block))
    }

    /// The block of every App but `except`: each one its Instances hold,
    /// including the Instances of an App being deleted, until its entry is gone,
    /// and the one each live App's Registry record names, so an Instance not
    /// started yet, during a restore or while its start is retried, keeps
    /// its block. Also each block Serve may still proxy to that `except`
    /// itself doesn't hold, such as one an App dropped while Serve was slow to
    /// leave it: a client of the old service would reach the block's next App.
    fn allocated_blocks(&self, apps: &BTreeMap<String, Entry>, except: &str) -> HashSet<u16> {
        let own = self.own_blocks(apps, except);
        let proxied = (self.proxied().into_iter())
            .filter_map(|port| self.port_range.block_of(port))
            .filter(|block| !own.contains(block));
        self.held_blocks(
            (apps.iter())
                .filter(|(name, _)| name.as_str() != except)
                .map(|(_, entry)| entry),
        )
        .into_iter()
        .chain(proxied)
        .collect()
    }

    /// Every port Serve proxies to, or may.
    fn proxied(&self) -> BTreeSet<u16> {
        (self.tailscale.as_ref()).map_or_else(BTreeSet::new, |tailscale| tailscale.proxied())
    }

    /// Whether Serve leads, or may lead, another service than its own to the
    /// port one of `scripts` would have in address block `block`. A port that
    /// none would listen on reaches no Worker, so it doesn't count.
    fn leads_another(&self, scripts: &[&str], block: u16, generation: u64) -> bool {
        (self.tailscale.as_ref()).is_some_and(|tailscale| {
            (scripts.iter())
                .zip(address_ports(&[block], generation))
                .any(|(script, port)| tailscale.leads_another(script, port))
        })
    }

    /// The refusal of App `app`'s blocks for `addresses` because of `error`,
    /// naming what keeps Serve where it is when that is the reason.
    async fn addresses_refused(
        &self,
        app: &str,
        addresses: &[&str],
        error: anyhow::Error,
    ) -> Error {
        let proxied = matches!(error.downcast_ref(), Some(SlotTaken::Proxied(_)));
        match (start_failed(app, error), &self.tailscale) {
            (Error::Conflict(refused), Some(tailscale)) if proxied => Error::Conflict(format!(
                "{refused}: {}",
                tailscale.cause(app, addresses).await
            )),
            (refused, _) => refused,
        }
    }

    /// The Port block and address blocks App `app` itself holds.
    fn own_blocks(&self, apps: &BTreeMap<String, Entry>, app: &str) -> HashSet<u16> {
        self.held_blocks(apps.get(app))
    }

    /// The Port blocks and address blocks `entries` hold: recorded, reserved
    /// for a candidate, or an Instance's until it is gone.
    fn held_blocks<'a>(&self, entries: impl IntoIterator<Item = &'a Entry>) -> HashSet<u16> {
        (entries.into_iter())
            .flat_map(|entry| {
                // An Active workerd DELETE can still be refused before its
                // tombstone. Keep its recorded port even if the racing Commit
                // reaped an unpublished child or the Instance was already down.
                // A refused App's block stays taken even as a tombstone, whose
                // cleanup waits.
                let recorded = (entry.deletion == Deletion::Live
                    || entry.refusal().is_some()
                    || (entry.deletion == Deletion::Active && entry.is_workerd()))
                .then_some(entry)
                .into_iter()
                .flat_map(|entry| [entry.port].into_iter().chain(entry.address_blocks.clone()));
                // A Roll's old Instance may hold blocks its successor dropped.
                let rolling =
                    (entry.workerd_roll.iter()).flat_map(|(_, old, candidate)| [old, candidate]);
                (entry.workerd.iter())
                    .chain(rolling)
                    .filter(|instance| instance.running())
                    .flat_map(|instance| instance.ingress_ports())
                    .chain(entry.workerd_pending_port)
                    .chain(entry.workerd_pending_blocks.iter().copied())
                    .chain(recorded)
                    .collect::<Vec<_>>()
            })
            .filter_map(|port| self.port_range.block_of(port))
            .collect()
    }
}

impl Error {
    pub fn message(&self) -> String {
        match self {
            Self::Invalid(message)
            | Self::Unauthorized(message)
            | Self::Forbidden(message)
            | Self::NotFound(message)
            | Self::Conflict(message) => message.clone(),
            Self::Internal(error) => format!("{error:#}"),
        }
    }

    /// The refusal of a `change`'s authority once the change is recorded, as
    /// `done` says.
    fn after(self, done: &str, change: &str) -> Self {
        match self {
            Self::Conflict(why) => Self::Conflict(format!(
                "{done}, but the {change}'s Stack lease was lost or its API token ended before it finished: {why}"
            )),
            other => other,
        }
    }
}

fn create_fallback(record: &Record, existing: Option<Record>) -> Result<Record, Error> {
    match existing {
        Some(stale) if stale.deleted => Ok(stale),
        Some(_) => Err(Error::Conflict(format!(
            "App {} already has a Registry record",
            record.app.name
        ))),
        None => Ok(Record {
            deleting: false,
            deleted: true,
            ..record.clone()
        }),
    }
}

/// Every App whose Instances count against the host budget.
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

fn legacy_refusal(name: &str) -> String {
    format!("App {name} is a legacy Registry record and requires the explicit INFRA-459 migration")
}

/// Why App `name`, stored in `layout`, may not be run or written, if so.
fn layout_refusal(name: &str, layout: Layout) -> Option<String> {
    (layout.check(crate::workerd::layout()).err()).map(|refusal| refusal.reason(name))
}

/// The refusal while another operation holds the App for itself.
fn busy(name: &str) -> Error {
    Error::Conflict(format!(
        "App {name} has a Roll or another exclusive operation in progress"
    ))
}

/// The App's entry, refused when the App doesn't exist, is being deleted, is
/// stopped for a copy, or is stored in a layout this organismd can't serve.
fn live_in<'a>(apps: &'a BTreeMap<String, Entry>, name: &str) -> Result<&'a Entry, Error> {
    let entry = present_in(apps, name)?;
    if let Some(copy) = &entry.copying {
        let why = copy.refusal(name).or_else(|| copy.held.clone());
        return Err(why.map_or_else(|| busy(name), Error::Conflict));
    }
    Ok(entry)
}

/// [`live_in`], for the copy that the App is stopped for.
fn present_in<'a>(apps: &'a BTreeMap<String, Entry>, name: &str) -> Result<&'a Entry, Error> {
    let entry = apps.get(name).ok_or_else(|| not_found(name))?;
    if let Some(reason) = entry.refusal() {
        return Err(Error::Conflict(reason));
    }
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
/// Service label for its Workers, is a Worker Service or the machine of
/// another App, live or still being deleted: each name is one Tailscale
/// Service's, `svc:<label>`, or one machine's. Another App holds each name
/// it is exposed under, or a Commit under way adds.
fn service_conflict(apps: &BTreeMap<String, Entry>, app: &App) -> Result<(), Error> {
    for other in apps.values().filter(|entry| entry.app.name != app.name) {
        let holds = other.holds(None);
        if app.name == other.app.name {
            continue;
        }
        if holds.machines.contains(&app.name) {
            return Err(Error::Conflict(format!(
                "App {} would take the tailnet name {}, which is the machine of App {}; choose another name",
                app.name, app.name, other.app.name
            )));
        }
        if holds.labels().any(|label| label == app.name) {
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
    /// Why nothing may run or write this App, when its stored layout is one
    /// this organismd can't serve. An App being deleted only has to be in one
    /// it knows: emptying its Prefix takes no conversion.
    fn refusal(&self) -> Option<String> {
        if self.deletion != Deletion::Live && self.layout.known(crate::workerd::layout()) {
            return None;
        }
        let reason = layout_refusal(&self.app.name, self.layout)?;
        Some(self.held.clone().unwrap_or(reason))
    }

    /// Whether workerd owns the App; see [`Record::is_workerd`].
    pub(crate) fn is_workerd(&self) -> bool {
        self.runtime == Some(crate::registry::Runtime::Workerd)
    }

    fn new(record: Record) -> Self {
        let logs = Arc::new(AppLogs::default());
        logs.set_scripts(deployed_scripts(&record.deployed));
        let name = record.app.name.clone();
        Self {
            app: record.app,
            layout: record.layout,
            managed_by: record.managed_by,
            previous_owner: record.previous_owner,
            class_keys: record.class_keys,
            sqlite_class_keys: record.sqlite_class_keys,
            workerd_peer_key: None,
            secret_set: record.secret_set,
            workerd: None,
            workerd_pending_port: None,
            workerd_pending_blocks: Vec::new(),
            workerd_committing: false,
            workerd_roll: None,
            held: None,
            start_error: None,
            // A tombstone is written only once no Instance can run.
            copying: (record.copying)
                .filter(|_| !record.deleting)
                .map(|mark| copy::CopyState::interrupted(&name, mark)),
            deletion: if record.deleting {
                Deletion::Pending
            } else {
                Deletion::Live
            },
            created: record.created,
            generation: record.generation,
            port: record.port,
            address_blocks: record.address_blocks,
            outbound_filter: record.outbound_filter,
            filter: Weak::new(),
            machine: record.machine,
            version: record.version,
            artifact: record.artifact,
            deployed: record.deployed,
            configs: HashMap::new(),
            runtime: record.runtime,
            exposing: None,
            migration_error: record.migration_error,
            stored: record.stored,
            roll_lock: Arc::default(),
            logs,
            deploys: Arc::default(),
            operators: watch::Sender::new(false),
            retry: Backoff::default(),
            cleanup_failures: 0,
            cleanup_error: None,
            cleanup_log_reason: None,
            next_cleanup_retry: None,
            cleanup_generation: 0,
            storage_use: None,
        }
    }

    fn can_publish(&self) -> bool {
        matches!(self.deletion, Deletion::Live | Deletion::Active)
            && match self.runtime {
                Some(crate::registry::Runtime::Celld) => false,
                // A crashed Instance waiting out its backoff keeps its
                // Service advertised (Serve answers 502 meanwhile).
                Some(crate::registry::Runtime::Workerd) => self.workerd.is_some(),
                None => false,
            }
    }

    /// The public port of the App: the one its Registry record names.
    fn public_port(&self) -> u16 {
        self.port
    }

    /// Where each of `services` leads: the listener of its own address, or
    /// the public port, and with it the Router, for an App without address
    /// blocks.
    fn served(&self, services: Vec<ServiceExposure>) -> Vec<ServedService> {
        let needs_caps = |worker: &commit::CommitWorker| {
            (worker.access.as_ref()).is_some_and(|access| access.requires_caps)
        };
        let workers = || self.deployed.iter().flat_map(|deployed| &deployed.workers);
        let any_needs_caps = workers().any(needs_caps);
        let addresses: HashMap<&str, u16> = (self.deployed.iter())
            .flat_map(Deployed::addresses)
            .zip(address_ports(&self.address_blocks, self.generation))
            .collect();
        (services.into_iter())
            .map(|exposure| match addresses.get(exposure.label.as_str()) {
                Some(&port) => ServedService {
                    port,
                    accept_access_cap: workers().any(|worker| {
                        worker.script.as_deref() == Some(&exposure.label) && needs_caps(worker)
                    }),
                    exposure,
                },
                None => ServedService {
                    port: self.public_port(),
                    accept_access_cap: any_needs_caps,
                    exposure,
                },
            })
            .collect()
    }

    /// The App's machine, if it has one, and what it serves: the listener of
    /// the Primary Worker, once an Instance says where that is. A delete
    /// changes nothing until it logs the machine out: what it serves holds its
    /// port, which another App could otherwise take.
    fn app_machine(&self) -> Option<AppMachine> {
        let machine = self.machine.as_ref()?;
        let primary = (self.deployed.as_ref()).and_then(Deployed::primary_address);
        let target = match primary {
            _ if self.deletion != Deletion::Live || !self.can_publish() => MachineTarget::Unchanged,
            None => MachineTarget::Nothing,
            Some(script) => {
                let exposure = ServiceExposure {
                    label: script.to_string(),
                    tags: None,
                };
                let served = self.served(vec![exposure]).remove(0);
                MachineTarget::Listener {
                    port: served.port,
                    accept_access_cap: served.accept_access_cap,
                }
            }
        };
        Some(AppMachine {
            name: machine.name.clone(),
            created: self.created,
            tags: (self.deployed.as_ref()).and_then(|deployed| deployed.machine_tags().cloned()),
            target,
            draining: self.deletion != Deletion::Live,
        })
    }

    /// The App's Registry record.
    fn record(&self) -> Record {
        Record {
            app: self.app.clone(),
            runtime: self.runtime,
            layout: self.layout,
            managed_by: self.managed_by.clone(),
            previous_owner: self.previous_owner.clone(),
            class_keys: self.class_keys.clone(),
            sqlite_class_keys: self.sqlite_class_keys.clone(),
            secret_set: self.secret_set.clone(),
            version: self.version.clone(),
            artifact: self.artifact.clone(),
            deployed: self.deployed.clone(),
            migration_error: self.migration_error.clone(),
            created: self.created,
            generation: self.generation,
            port: self.public_port(),
            address_blocks: self.address_blocks.clone(),
            outbound_filter: self.outbound_filter,
            machine: self.machine.clone(),
            copying: self.copying.as_ref().map(|copy| copy.mark.clone()),
            deleting: self.deletion != Deletion::Live,
            deleted: false,
            nonce: String::new(),
            stored: None,
        }
    }

    /// Whether the App's last Commit deployed the Artifact `id`.
    fn names_artifact(&self, id: &str) -> bool {
        self.artifact.as_deref() == Some(id)
            || (self.deployed.iter())
                .flat_map(|deployed| &deployed.workers)
                .any(|worker| worker.artifact == id)
    }

    /// Forgets the configs of Artifacts the App no longer names.
    fn drop_unused_configs(&mut self) {
        let mut configs = std::mem::take(&mut self.configs);
        configs.retain(|id, _| self.names_artifact(id));
        self.configs = configs;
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
        let candidate =
            (self.workerd_roll.as_ref()).map(|(generation, _, candidate)| (candidate, *generation));
        let instances: Vec<InstanceView> = (self.workerd.iter())
            .map(|instance| (instance, self.generation))
            .chain(candidate)
            .map(|(instance, generation)| instance.view(&self.app.name, generation))
            .collect();
        AppView {
            name: self.app.name.clone(),
            owner: self.app.owner.clone(),
            previous_owner: self.previous_owner.clone(),
            managed_by: self.managed_by.clone(),
            memory_mb: self.app.memory_mb,
            record_requests: self.app.record_requests,
            protect: self.app.protect,
            env: self.app.env.clone(),
            storage_use: self.storage_use,
            storage_warn_at_mb: self.app.storage_warn_at_mb,
            storage_warning: (self.app.storage_warn_at_mb)
                .zip(self.storage_use)
                .is_some_and(|(mb, usage)| usage.bytes > mb.saturating_mul(1024 * 1024)),
            deleting: self.deletion != Deletion::Live,
            cleanup_error: self.cleanup_error.clone(),
            next_cleanup_retry,
            cleanup_retry_remaining_ms,
            start_error: self
                .refusal()
                .or_else(|| self.copying.as_ref()?.held.clone())
                .or_else(|| self.copying.as_ref()?.refusal(&self.app.name))
                .or_else(|| self.start_error.clone()),
            copying: self.copying.as_ref().map(copy::CopyState::view),
            rollback_error: None,
            migration_error: self.migration_error.clone(),
            version: self.version.clone(),
            artifact: self.artifact.clone(),
            workers: self.worker_views(),
            last_deploy_generation: self.deploys.written(),
            default_script: (self.deployed.as_ref())
                .and_then(|deployed| deployed.default_script.clone()),
            // Filled in by `Supervisor::with_service`, which knows more.
            machine: (self.machine.as_ref())
                .map(|machine| MachineView::unknown(machine.name.clone())),
            port: self.public_port(),
            instance_health: InstanceHealthView {
                ready: instances.iter().filter(|instance| instance.ready).count(),
                total: instances.len(),
            },
            instances,
            roll: self
                .workerd_roll
                .as_ref()
                .filter(|(_, old, candidate)| old.running() && candidate.running())
                .map(|(generation, old, _)| RollView {
                    state: RollState::Rolling,
                    generation: *generation,
                    overcommit_mb: Some(old.ceiling_mb),
                    error: None,
                }),
            outbound: self.filter.upgrade().map(|filter| filter.view()),
            // Filled in by `Supervisor::with_service`, which holds them.
            storage_credentials: None,
        }
    }
}

/// Where in its App's block an Instance starts, named by a port in that block.
#[derive(Clone, Copy)]
enum Placement {
    /// Its generation's slot of the block, else that slot of the next free
    /// block: an Instance starting, or starting again as itself.
    Keep(u16),
    /// Its generation's slot of the block, or the start fails: a Roll's
    /// Instance, and a restart while a Roll runs, as both Instances share the block.
    Stay(u16),
}

/// The public port of the Instance of `generation` in an App's `block`: slot A,
/// the block's first port, for an even generation, and slot B, its third,
/// for an odd one, so a Roll's two Instances never share one. Its operator port
/// is the next.
fn slot(block: u16, generation: u64) -> u16 {
    block + if generation.is_multiple_of(2) { 0 } else { 2 }
}

/// How many addresses one address block serves, each with a port in either Slot.
const ADDRESSES_PER_BLOCK: usize = 2;

/// The port of each address of the Instance of `generation` in `blocks`, in
/// address order (ADR 0035).
fn address_ports(blocks: &[u16], generation: u64) -> impl Iterator<Item = u16> {
    (blocks.iter()).flat_map(move |block| {
        let first = slot(*block, generation);
        [first, first + 1]
    })
}

/// `portRange` has no block left for an App.
#[derive(Debug)]
struct PortsExhausted(PortRange);

impl std::fmt::Display for PortsExhausted {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "portRange {} has no free port block: other Apps hold or other processes bind every one",
            self.0
        )
    }
}

impl std::error::Error for PortsExhausted {}

/// No block can be given out: an App's machine may still lead to a port of
/// any. Never names that App, since another App's deploy token reads it.
#[derive(Debug)]
struct PortsUnknown;

impl std::fmt::Display for PortsUnknown {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(
            "no new port block can be given out until an App's Tailscale machine, whose last ports are unknown, has rejoined the tailnet and serves nothing old; organismd's log names it",
        )
    }
}

impl std::error::Error for PortsUnknown {}

/// The slot of a block an Instance must start in, whose first port this is, is
/// taken.
#[derive(Debug)]
enum SlotTaken {
    /// The slot of the App's Port block.
    Public(u16),
    /// The slot of one of its address blocks.
    Address(u16),
    /// The slot of one of its address blocks, by Serve: nothing listens there,
    /// but another Worker's service still leads to it.
    Proxied(u16),
}

impl std::fmt::Display for SlotTaken {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Public(port) => write!(
                f,
                "public port {port} or operator port {}, the Instance's slot of the App's port block, is taken",
                port.wrapping_add(1)
            ),
            Self::Address(port) => write!(
                f,
                "port {port} or {}, the Instance's slot of one of the App's address blocks, is taken",
                port.wrapping_add(1)
            ),
            Self::Proxied(port) => write!(
                f,
                "Tailscale Serve still leads to port {port} or {}, the Instance's slot of one of the App's address blocks, for another Worker; try again once it has moved on. The tailnet is behind, not the App",
                port.wrapping_add(1)
            ),
        }
    }
}

impl std::error::Error for SlotTaken {}

/// An Instance of App `name` that could not start: a conflict when the port
/// range is exhausted, a machine's ports are unknown or the Instance's slot is
/// taken, which the operator resolves, else an internal error.
fn start_failed(name: &str, error: anyhow::Error) -> Error {
    if let Some(exhausted) = error.downcast_ref::<PortsExhausted>() {
        return Error::Conflict(format!("App {name}: {exhausted}"));
    }
    if let Some(unknown) = error.downcast_ref::<PortsUnknown>() {
        return Error::Conflict(format!("App {name}: {unknown}"));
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
/// ports before workerd binds them; a process outside organismd can still
/// take one first, and supervision handles the Instance's bind failure.
fn bindable(port: u16) -> bool {
    TcpListener::bind(loopback(port)).is_ok()
}

/// The public port `public` and the operator port after it, when nothing is
/// bound to either.
fn free_slot(public: u16) -> Option<(SocketAddr, SocketAddr)> {
    let operator = public.checked_add(1)?;
    (bindable(public) && bindable(operator)).then(|| (loopback(public), loopback(operator)))
}

/// Removes everything in `dir`, a deleted App's data directory, but its
/// machine's state, which the tailnet still knows, and `dir` itself when
/// nothing is left.
fn remove_app_dir(dir: &std::path::Path) -> anyhow::Result<()> {
    let kept = machine_state_dir(dir);
    if !kept.exists() {
        return remove_dir(dir);
    }
    reopen(dir).with_context(|| format!("reopen {}", dir.display()))?;
    let entries = std::fs::read_dir(dir).with_context(|| format!("list {}", dir.display()))?;
    for entry in entries {
        let path = entry?.path();
        if path != kept {
            remove_dir(&path)?;
        }
    }
    Ok(())
}

/// Removes `dir` and everything in it, whatever modes an Instance left there:
/// the sandbox can't refuse it `chmod`.
fn remove_dir(dir: &std::path::Path) -> anyhow::Result<()> {
    let removed = std::fs::remove_dir_all(dir).or_else(|error| {
        if error.kind() != std::io::ErrorKind::PermissionDenied {
            return Err(error);
        }
        reopen_tree(dir)?;
        std::fs::remove_dir_all(dir)
    });
    match removed {
        Err(error) if error.kind() != std::io::ErrorKind::NotFound => {
            Err(error).with_context(|| format!("remove {}", dir.display()))
        }
        _ => Ok(()),
    }
}

/// Lets organismd list and change the directory `dir` again. Anything else,
/// and a `dir` that doesn't exist, is left alone.
fn reopen(dir: &std::path::Path) -> std::io::Result<()> {
    use std::os::unix::fs::PermissionsExt as _;
    let found = match std::fs::symlink_metadata(dir) {
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        found => found?,
    };
    let mode = found.permissions().mode();
    if !found.is_dir() || mode & 0o700 == 0o700 {
        return Ok(());
    }
    std::fs::set_permissions(dir, std::fs::Permissions::from_mode(mode | 0o700))
}

/// [`reopen`]s `dir` and every directory in it, following no symlink.
fn reopen_tree(dir: &std::path::Path) -> std::io::Result<()> {
    reopen(dir)?;
    for entry in std::fs::read_dir(dir)? {
        let entry = entry?;
        if entry.file_type()?.is_dir() {
            reopen_tree(&entry.path())?;
        }
    }
    Ok(())
}

/// How much of [`saver::STOP_BUDGET`] waiting for the receivers may take.
const DRAIN_BUDGET: Duration = Duration::from_secs(1);

/// How often metrics are saved: [`saver::INTERVAL`]. A debug build takes
/// `ORGANISM_TEST_METRICS_SAVE_MS` instead, for tests that can't wait that long.
fn save_interval() -> Duration {
    let test = cfg!(debug_assertions)
        .then(|| std::env::var("ORGANISM_TEST_METRICS_SAVE_MS").ok())
        .flatten();
    let test = test.and_then(|millis| millis.parse().ok());
    test.map_or(saver::INTERVAL, Duration::from_millis)
}

#[cfg(test)]
mod port_tests {
    use super::*;

    /// A Supervisor whose `portRange` is three blocks of free ports,
    /// below the kernel's ephemeral range so no other test's socket takes
    /// one meanwhile, and in `ORGANISM_TEST_PORT_RANGE` when it is set. Each
    /// call takes other blocks, so tests running side by side share none.
    pub(super) fn supervisor() -> (Supervisor, u16) {
        static NEXT: std::sync::LazyLock<std::sync::atomic::AtomicU16> =
            std::sync::LazyLock::new(|| {
                let seed = crate::token::random::<2>().map(u16::from_ne_bytes).unwrap();
                // Halved, so the count never wraps.
                (seed / 2).into()
            });
        let (from, to) =
            std::env::var("ORGANISM_TEST_PORT_RANGE")
                .ok()
                .map_or((30000, 32699), |range| {
                    let (from, to) = range.split_once('-').expect("<first>-<last>");
                    (from.trim().parse().unwrap(), to.trim().parse().unwrap())
                });
        let starts = (to - from + 1) / (3 * BLOCK_PORTS);
        let first = (0..starts)
            .map(|_| NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed) % starts)
            .map(|start| from + start * 3 * BLOCK_PORTS)
            .find(|first| (0..3 * BLOCK_PORTS).all(|offset| bindable(first + offset)))
            .expect("twelve free consecutive ports");
        let config = crate::config::Config::parse(
            r#"{"bucket":"test-ports","endpoint":"http://127.0.0.1:1","budget":{"memoryMb":2048}}"#,
        )
        .unwrap();
        let credentials = crate::config::Credentials {
            access_key_id: "test".to_string(),
            secret_access_key: "test".to_string(),
            session_token: None,
        };
        let bucket = Bucket::new(&config, &credentials).unwrap();
        let supervisor = Supervisor::new(
            StorageAccess::new(
                &config,
                Arc::new(crate::storage::AppCredentials::new(&config, &credentials, None).unwrap()),
            ),
            bucket.clone(),
            config.bucket.clone(),
            config.data_dir.clone(),
            config.budget.clone(),
            Registry::new(bucket.clone()),
            None,
        )
        .with_port_range(PortRange {
            first,
            last: first + 3 * BLOCK_PORTS - 1,
        });
        (supervisor, first)
    }

    /// What stores the metrics writes through the bucket the Supervisor was
    /// given, and so its lease's fence.
    #[tokio::test]
    async fn no_metrics_write_gets_past_a_lost_bucket_lease() {
        let config = crate::config::Config::parse(
            r#"{"bucket":"own","endpoint":"http://127.0.0.1:1","budget":{"memoryMb":2048}}"#,
        )
        .unwrap();
        let credentials = crate::config::Credentials {
            access_key_id: "test".to_string(),
            secret_access_key: "test".to_string(),
            session_token: None,
        };
        let fence = tokio_util::sync::CancellationToken::new();
        let bucket = Bucket::new(&config, &credentials)
            .unwrap()
            .fenced(fence.clone());
        let supervisor = Supervisor::new(
            StorageAccess::new(
                &config,
                Arc::new(crate::storage::AppCredentials::new(&config, &credentials, None).unwrap()),
            ),
            bucket.clone(),
            config.bucket.clone(),
            config.data_dir.clone(),
            config.budget.clone(),
            Registry::new(bucket),
            None,
        );
        fence.cancel();
        // Refused here, not by the store, which nothing listens for.
        let path = object_store::path::Path::from("_organism/metrics/shop/hour-00");
        let objects = supervisor.saver.objects();
        let refused = crate::metrics::saver::Objects::put(objects, &path, Vec::new()).await;
        let error = format!("{:#}", refused.unwrap_err());
        assert!(error.contains("lease"), "{error}");
    }

    /// The Apps, each tracked with the public port its record names.
    pub(super) fn apps(ports: &[(&str, u16)]) -> BTreeMap<String, Entry> {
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
    fn an_instance_keeps_its_slot_of_its_apps_block() {
        let (supervisor, first) = supervisor();
        let block = first + BLOCK_PORTS;
        let apps = apps(&[("shop", block)]);
        for generation in [0, 1] {
            for placement in [Placement::Keep(block + 1), Placement::Stay(block + 3)] {
                let port = public(supervisor.instance_ports(&apps, "shop", generation, placement));
                assert_eq!(port, slot(block, generation));
            }
        }
    }

    #[test]
    fn a_taken_slot_moves_the_app_to_the_next_free_block_unless_it_must_stay() {
        let (supervisor, first) = supervisor();
        let apps = apps(&[("shop", first), ("other", first + BLOCK_PORTS)]);
        let _squatter = TcpListener::bind(loopback(first + 3)).unwrap();
        let port = public(supervisor.instance_ports(&apps, "shop", 1, Placement::Keep(first)));
        assert_eq!(port, slot(first + 2 * BLOCK_PORTS, 1));
        let error = supervisor
            .instance_ports(&apps, "shop", 1, Placement::Stay(first))
            .unwrap_err();
        assert_eq!(
            error.to_string(),
            format!(
                "public port {} or operator port {}, the Instance's slot of the App's port block, is taken",
                first + 2,
                first + 3
            )
        );
    }

    #[test]
    fn an_app_gets_only_a_block_whose_two_slots_are_free() {
        let (supervisor, first) = supervisor();
        let second = first + BLOCK_PORTS;
        // Slot B's public port in one block, its cluster port in the next.
        let _public = TcpListener::bind(loopback(slot(first, 1))).unwrap();
        let _cluster = TcpListener::bind(loopback(slot(second, 1) + 1)).unwrap();
        let free = second + BLOCK_PORTS;
        // Another test's forked child can hold a copy of a probe's listener
        // for a moment, so the one free block may look taken at first.
        fn retried<T>(attempt: impl Fn() -> anyhow::Result<T>) -> anyhow::Result<T> {
            let deadline = std::time::Instant::now() + Duration::from_secs(5);
            loop {
                match attempt() {
                    Err(_) if std::time::Instant::now() < deadline => {
                        std::thread::sleep(Duration::from_millis(5));
                    }
                    result => return result,
                }
            }
        }
        // A new App's block is looked for from a random port on.
        for _ in 0..32 {
            let block = retried(|| supervisor.new_block(&apps(&[]), "shop"));
            assert_eq!(block.unwrap(), free);
        }

        // An App stays in its block while its own slot is free, and moves
        // only to a block it can Roll in.
        let apps = apps(&[("shop", first)]);
        let kept = supervisor.instance_ports(&apps, "shop", 0, Placement::Keep(first));
        assert_eq!(public(kept), first);
        let moved = retried(|| supervisor.instance_ports(&apps, "shop", 1, Placement::Keep(first)));
        assert_eq!(public(moved), slot(free, 1));
        let _slot_a = retried(|| Ok(TcpListener::bind(loopback(free))?)).unwrap();
        let error = supervisor
            .instance_ports(&apps, "shop", 1, Placement::Keep(first))
            .unwrap_err();
        assert!(error.downcast_ref::<PortsExhausted>().is_some(), "{error}");
    }

    #[test]
    fn an_address_keeps_its_place_in_its_block_in_either_slot() {
        assert_eq!(
            address_ports(&[100, 208], 0).collect::<Vec<_>>(),
            [100, 101, 208, 209]
        );
        assert_eq!(
            address_ports(&[100, 208], 3).collect::<Vec<_>>(),
            [102, 103, 210, 211]
        );
    }

    #[test]
    fn an_app_holds_one_address_block_for_every_two_addresses() {
        let (supervisor, first) = supervisor();
        let (second, third) = (first + BLOCK_PORTS, first + 2 * BLOCK_PORTS);
        let apps = apps(&[("shop", second)]);
        let blocks = |generation, addresses, recorded: &[u16], rolling| {
            let public = slot(second, generation);
            let recorded = (recorded, rolling);
            let scripts = &["a", "b", "c", "d", "e"][..addresses];
            supervisor.address_blocks(&apps, "shop", generation, public, scripts, recorded)
        };
        assert_eq!(blocks(0, 0, &[], false).unwrap(), [0u16; 0]);
        assert_eq!(blocks(0, 1, &[], false).unwrap(), [third]);
        assert_eq!(blocks(0, 2, &[], false).unwrap(), [third]);
        // Never its own Port block, though no other App holds that.
        assert_eq!(blocks(0, 3, &[], false).unwrap(), [third, first]);
        assert_eq!(blocks(1, 3, &[first], true).unwrap(), [first, third]);
        assert_eq!(blocks(1, 1, &[first, third], true).unwrap(), [first]);
        let error = blocks(0, 5, &[], false).unwrap_err();
        assert!(error.downcast_ref::<PortsExhausted>().is_some(), "{error}");
    }

    #[test]
    fn a_taken_address_block_is_replaced_alone_and_never_during_a_roll() {
        let (supervisor, first) = supervisor();
        let (second, third) = (first + BLOCK_PORTS, first + 2 * BLOCK_PORTS);
        let apps = apps(&[("shop", first)]);
        // Slot B of the recorded block: slot A's Instance stays there.
        let _squatter = TcpListener::bind(loopback(second + 3)).unwrap();
        let blocks = |generation, rolling| {
            let public = slot(first, generation);
            let recorded: (&[u16], bool) = (&[second], rolling);
            supervisor.address_blocks(&apps, "shop", generation, public, &["a", "b"], recorded)
        };
        assert_eq!(blocks(0, false).unwrap(), [second]);
        assert_eq!(blocks(1, false).unwrap(), [third]);
        assert_eq!(
            blocks(1, true).unwrap_err().to_string(),
            format!(
                "port {} or {}, the Instance's slot of one of the App's address blocks, is taken",
                second + 2,
                second + 3
            )
        );
    }

    #[test]
    fn address_blocks_are_kept_from_other_apps_and_from_the_port_block() {
        let (supervisor, first) = supervisor();
        let (second, third) = (first + BLOCK_PORTS, first + 2 * BLOCK_PORTS);
        let mut apps = apps(&[("shop", first)]);
        apps.get_mut("shop").unwrap().address_blocks = vec![second];
        assert_eq!(supervisor.new_block(&apps, "blog").unwrap(), third);
        // Nor does the App's own Port block move into one.
        let _squatter = TcpListener::bind(loopback(first)).unwrap();
        let moved = supervisor.instance_ports(&apps, "shop", 0, Placement::Keep(first));
        assert_eq!(public(moved), third);
        apps.get_mut("shop").unwrap().workerd_pending_blocks = vec![third];
        let error = supervisor.new_block(&apps, "blog").unwrap_err();
        assert!(error.downcast_ref::<PortsExhausted>().is_some(), "{error}");
    }

    #[test]
    fn a_moved_range_never_puts_an_address_in_the_port_block() {
        let (supervisor, first) = supervisor();
        // Blocks now start one port later, so slot B's public port and the
        // next block's first port fall in one block.
        let supervisor = supervisor.with_port_range(PortRange {
            first: first + 1,
            last: first + 3 * BLOCK_PORTS - 1,
        });
        let mut apps = apps(&[("shop", first + 2)]);
        apps.get_mut("shop").unwrap().address_blocks = vec![first + 4];
        let kept = supervisor.instance_ports(&apps, "shop", 1, Placement::Keep(first + 2));
        let kept = public(kept);
        assert_eq!(kept, first + 3);
        let recorded: (&[u16], bool) = (&[first + 4], false);
        let blocks = supervisor.address_blocks(&apps, "shop", 1, kept, &["a"], recorded);
        assert_eq!(blocks.unwrap(), [first + 5]);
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
            .instance_ports(&apps, "shop", 0, Placement::Keep(first + 2 * BLOCK_PORTS))
            .unwrap_err();
        assert!(error.downcast_ref::<PortsExhausted>().is_some(), "{error}");
        let freed = apps.into_iter().filter(|(name, _)| name != "one").collect();
        assert_eq!(supervisor.new_block(&freed, "shop").unwrap(), first);
    }
}

#[cfg(test)]
mod create_fallback_tests {
    use super::*;

    fn undeployed_record() -> Record {
        serde_json::from_value(serde_json::json!({
            "app": { "name": "shop" },
            "runtime": "workerd",
            "created": 2,
            "generation": 0,
            "port": 4100
        }))
        .unwrap()
    }

    #[test]
    fn a_fresh_create_falls_back_to_an_inactive_record() {
        let record = undeployed_record();
        let fallback = create_fallback(&record, None).ok().unwrap();
        let mut expected = serde_json::to_value(&record).unwrap();
        expected["deleted"] = true.into();
        assert_eq!(serde_json::to_value(fallback).unwrap(), expected);
    }

    #[test]
    fn a_replacement_create_falls_back_to_the_previous_deleted_record() {
        let record = undeployed_record();
        let previous = Record {
            created: 1,
            deleted: true,
            nonce: "previous-write".to_string(),
            ..undeployed_record()
        };
        let expected = serde_json::to_value(&previous).unwrap();
        let fallback = create_fallback(&record, Some(previous)).ok().unwrap();
        assert_eq!(serde_json::to_value(fallback).unwrap(), expected);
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
            r#"{{"bucket":"test-delete","endpoint":"http://{}","budget":{{"memoryMb":2048}}}}"#,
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
            StorageAccess::new(
                &config,
                Arc::new(crate::storage::AppCredentials::new(&config, &credentials, None).unwrap()),
            ),
            bucket.clone(),
            config.bucket.clone(),
            config.data_dir.clone(),
            config.budget.clone(),
            Registry::new(bucket.clone()),
            None,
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
            .prepare_delete("shop", Authority::default())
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

#[cfg(test)]
mod config_cache_tests {
    use super::*;

    fn deployed(artifacts: &[&str]) -> Option<Deployed> {
        let workers: Vec<_> = (artifacts.iter().enumerate())
            .map(|(index, id)| serde_json::json!({ "artifact": id, "script": format!("w{index}") }))
            .collect();
        serde_json::from_value(serde_json::json!({ "workers": workers, "defaultScript": "w0" }))
            .unwrap()
    }

    fn apps(names: &[&str]) -> BTreeMap<String, Entry> {
        let entry = |name: &str| {
            let record: Record = serde_json::from_value(serde_json::json!({
                "app": { "name": name },
                "created": 1,
                "generation": 0,
                "port": 1
            }))
            .unwrap();
            let mut entry = Entry::new(record);
            entry.deployed = deployed(&["a", "b"]);
            (name.to_owned(), entry)
        };
        names.iter().map(|name| entry(name)).collect()
    }

    fn config(json: &str) -> Arc<commit::ArtifactConfig> {
        serde_json::value::RawValue::from_string(json.to_owned())
            .unwrap()
            .into()
    }

    fn kept(apps: &BTreeMap<String, Entry>, name: &str) -> BTreeSet<String> {
        apps[name].configs.keys().cloned().collect()
    }

    #[test]
    fn an_app_keeps_only_the_configs_of_artifacts_it_names() {
        let mut apps = apps(&["shop"]);
        let config = config("{}");
        let keep = |apps: &mut _, id| keep_config(apps, "shop", id, &config, CONFIG_CACHE_BYTES);
        keep(&mut apps, "a");
        keep(&mut apps, "b");
        assert_eq!(kept(&apps, "shop"), ["a".into(), "b".into()].into());

        let entry = apps.get_mut("shop").unwrap();
        entry.deployed = deployed(&["b", "c"]);
        entry.drop_unused_configs();
        assert_eq!(kept(&apps, "shop"), ["b".into()].into());

        // Its read began before the Commit that dropped it.
        keep(&mut apps, "a");
        assert_eq!(kept(&apps, "shop"), ["b".into()].into());
    }

    #[test]
    fn the_configs_of_all_apps_share_one_budget() {
        let mut apps = apps(&["blog", "shop"]);
        let config = config(r#"{"vars":{"A":"1"}}"#);
        let budget = 2 * config_bytes("a", &config);
        keep_config(&mut apps, "blog", "a", &config, budget);
        // Kept already, as when two first requests read it at once.
        keep_config(&mut apps, "blog", "a", &config, budget);
        keep_config(&mut apps, "shop", "a", &config, budget);
        keep_config(&mut apps, "shop", "b", &config, budget);
        assert_eq!(kept(&apps, "blog"), ["a".into()].into());
        assert_eq!(kept(&apps, "shop"), ["a".into()].into());

        // What one App drops is room for another.
        apps.remove("blog");
        keep_config(&mut apps, "shop", "b", &config, budget);
        assert_eq!(kept(&apps, "shop"), ["a".into(), "b".into()].into());
    }

    #[test]
    fn only_a_live_app_keeps_configs() {
        let mut apps = apps(&["shop"]);
        let config = config("{}");
        for deletion in [Deletion::Active, Deletion::Pending, Deletion::Uncertain] {
            apps.get_mut("shop").unwrap().deletion = deletion;
            keep_config(&mut apps, "shop", "a", &config, CONFIG_CACHE_BYTES);
            assert_eq!(kept(&apps, "shop"), BTreeSet::new());
        }
        // A refused delete makes the App live again.
        apps.get_mut("shop").unwrap().deletion = Deletion::Live;
        keep_config(&mut apps, "shop", "a", &config, CONFIG_CACHE_BYTES);
        assert_eq!(kept(&apps, "shop"), ["a".into()].into());
    }
}

#[cfg(test)]
mod layout_refusal_tests {
    use super::*;

    #[test]
    fn an_entry_keeps_its_layout_and_is_refused_every_change_when_it_is_unknown() {
        let record: Record = serde_json::from_value(serde_json::json!({
            "app": { "name": "shop" },
            "layout": { "number": 3 },
            "created": 1,
            "generation": 0,
            "port": 1
        }))
        .unwrap();
        let entry = Entry::new(record);
        assert_eq!(entry.record().layout, Layout::of(3));
        let reason = entry.view().start_error.expect("a startError");
        let apps = BTreeMap::from([("shop".to_string(), entry)]);
        assert!(matches!(
            live_in(&apps, "shop"),
            Err(Error::Conflict(refused)) if refused == reason
        ));
    }
}
