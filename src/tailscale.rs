//! organismd's own tailnet node (ADR 0009): a `tailscaled` organismd spawns
//! and supervises in userspace networking, with its state under the data
//! directory and its LocalAPI on a socket in a private directory with a
//! short path ([`socket_dir`]). A node with no state joins with a single-use
//! auth key minted from the OAuth client secret in [`SECRET_ENV`]; the
//! secret itself never reaches `tailscaled`, the config, the bucket, logs,
//! or status.
//!
//! `tailscaled` runs only while organismd holds the Bucket lease: the daemon
//! starts it after taking the lease, kills it with every Instance when the fence
//! fires, and stops it after the Instances drain on a clean stop.
//!
//! Once the node is on the tailnet, each Worker of a live App that its
//! Commit gives a Service gets a Tailscale Service, `svc:<script>`, all of
//! an App's proxying to the same Instance: organismd defines it through the
//! Tailscale API, serves it by
//! proxying straight to the App's Instance on its loopback public port (ADR
//! 0010), and only then advertises it, since advertising an undefined
//! service never creates it. When the Instance's port changes, only the serve
//! config follows it; the definition and advertisement stay as they are. A
//! Instance's health never unadvertises its service: Serve answers 502 for it.
//! The same reconcile runs whenever the live Apps change, after every join,
//! and periodically, and leaves nothing else in `tailscaled`'s serve config
//! or advertised services. Each App's
//! service state (`defining`, `awaitingApproval`, `serving`, `conflict` or
//! `error`) is kept in memory for status; approval is read from the node's
//! `Self.CapMap["service-host"]`, and an advertised service not yet approved
//! is advertised again on every pass, since the node never re-checks a
//! definition on its own.
//!
//! An App whose Registry record gives it a machine also has a `tailscaled` of
//! its own ([`machine`], ADR 0035), run and joined by the same code
//! ([`Node`]), which serves its Primary Worker and never hosts a service.
//!
//! With `apiService` set, the API Service, `svc:<apiService>`, is kept the
//! same way, proxying to the TCP API at `api.listen`, whose bearer token
//! still guards every request, and marked as the Organism's API Service.
//!
//! A deleted App's cleanup stops serving and advertising its services and
//! deletes their definitions ([`Tailscaled::remove_services`]); a Worker
//! Service a live App drops is deleted by the next pass. A clean stop
//! drains every service but keeps the definitions, so each service keeps its
//! address when organismd starts again. A deleted App's machine is logged out,
//! which frees its name ([`Tailscaled::remove_machine`]).

use std::collections::{BTreeMap, BTreeSet};
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};
use std::os::unix::ffi::OsStrExt as _;
use std::os::unix::fs::{DirBuilderExt as _, FileTypeExt as _, MetadataExt as _};
use std::path::{Path, PathBuf};
use std::process::{ExitStatus, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};

use anyhow::{Context, bail};
use bytes::Bytes;
use hyper::Method;
use hyper::header::{HeaderMap, HeaderName};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sha2::{Digest as _, Sha256};
use tokio::net::UnixStream;
use tokio::process::{Child, Command};
use tokio::sync::{Notify, watch};
use tokio_util::sync::CancellationToken;

use crate::config::{self, TailscaleConfig};
use crate::daemon::{check_owned_by_us, ensure_private_dir};
use crate::log::pass_through;
use crate::outbound::policy::HostedMachine;
use crate::process::{inherited_env, supervise};
use crate::public::write_atomic;
use crate::supervisor::backoff::Backoff;

mod acme;
mod copies;
mod machine;
use acme::Account;
pub use copies::Copies;
use machine::Machines;
pub use machine::{AppMachine, MachineTarget, MachineView, machine_state_dir};

/// The daemon's environment variable holding the OAuth client secret, with
/// the `auth_keys` and `services` scopes.
pub const SECRET_ENV: &str = "ORGANISM_TAILSCALE_CLIENT_SECRET";

/// The oldest `tailscaled` with the LocalAPI and Services support organismd
/// drives, and the fixes in Serve and Services for TS-2026-005, TS-2026-007
/// and TS-2026-008.
const MIN_VERSION: (u64, u64, u64) = (1, 98, 9);

/// The Host every LocalAPI request names; `tailscaled` refuses others.
pub const LOCALAPI_HOST: &str = "local-tailscaled.sock";

/// How long `tailscaled` may take to serve its LocalAPI after it starts.
const SOCKET_TIMEOUT: Duration = Duration::from_secs(30);
/// How long a joining node may take to reach `Running`.
const RUNNING_TIMEOUT: Duration = Duration::from_secs(60);
/// The bound on one LocalAPI request.
const LOCALAPI_TIMEOUT: Duration = Duration::from_secs(10);
/// The bound on reading the node's state for status.
const STATUS_TIMEOUT: Duration = Duration::from_secs(2);
/// How long a stopping `tailscaled` may take to exit before it is killed.
const STOP_GRACE: Duration = Duration::from_secs(10);
/// How long a minted auth key stays valid; it is used at once.
const KEY_EXPIRY_SECONDS: u64 = 300;
/// How often a node whose services are in place checks them again.
const RECHECK_INTERVAL: Duration = Duration::from_secs(30);
/// How soon a node with a service awaiting approval first checks again; the
/// wait doubles up to [`RECHECK_INTERVAL`] while nothing changes.
const APPROVAL_INTERVAL: Duration = Duration::from_secs(2);
/// The node capability listing each service the node is approved to host.
const SERVICE_HOST_CAP: &str = "service-host";
/// How long before an access token's expiry organismd stops using it.
const TOKEN_MARGIN: Duration = Duration::from_secs(60);
/// How long a clean stop may spend draining the services.
const DRAIN_TIMEOUT: Duration = Duration::from_secs(10);

/// The OAuth client secret, kept out of `Debug` output.
#[derive(Clone)]
pub struct Secret(String);

impl std::fmt::Debug for Secret {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Secret(..)")
    }
}

/// The OAuth client secret from the daemon's environment, so it never sits
/// in the config file.
pub fn secret_from_env() -> anyhow::Result<Secret> {
    match std::env::var(SECRET_ENV) {
        Ok(secret) if !secret.trim().is_empty() => Ok(Secret(secret)),
        _ => bail!(
            "tailscale is configured, but the OAuth client secret is missing: set {SECRET_ENV} in organismd's environment"
        ),
    }
}

/// Refuses a `tailscaled` on PATH older than [`MIN_VERSION`], the way a
/// mismatched workerd is refused.
pub fn check_version() -> anyhow::Result<()> {
    let output = std::process::Command::new("tailscaled")
        .arg("--version")
        .output()
        .context("run `tailscaled --version`; is tailscaled on PATH?")?;
    if !output.status.success() {
        bail!(
            "`tailscaled --version` failed ({}): {}",
            output.status,
            String::from_utf8_lossy(&output.stderr).trim()
        );
    }
    let stdout = String::from_utf8_lossy(&output.stdout);
    let found = stdout.split_whitespace().next().unwrap_or("");
    let (major, minor, patch) = MIN_VERSION;
    match parse_version(found) {
        Some(version) if version >= MIN_VERSION => Ok(()),
        Some(_) => bail!(
            "tailscaled on PATH is version {found}, but organismd needs {major}.{minor}.{patch} or newer; install a newer tailscaled"
        ),
        None => bail!("`tailscaled --version` printed no version organismd understands: {found:?}"),
    }
}

/// The major, minor and patch of a version such as `1.102.4` or
/// `1.98.9-t1234`.
fn parse_version(version: &str) -> Option<(u64, u64, u64)> {
    let mut parts = version.split(['.', '-']);
    let major = parts.next()?.parse().ok()?;
    let minor = parts.next()?.parse().ok()?;
    let patch = parts.next()?.parse().ok()?;
    Some((major, minor, patch))
}

/// The directory for the LocalAPI sockets of the Organism whose data
/// directory is `data_dir`: `organism-<hash>` in `$XDG_RUNTIME_DIR`, else in
/// `run` under the user's state directory. It never depends on how deep
/// `data_dir` is, which could overflow `sun_path`. `tailscaled` lets anyone
/// who can open its socket control the node, so call [`ensure_socket_dir`]
/// before a socket goes there.
pub fn socket_dir(data_dir: &Path) -> PathBuf {
    let hash = crate::token::hex(&Sha256::digest(data_dir.as_os_str().as_bytes())[..8]);
    config::tailscale_runtime_dir().join(format!("organism-{hash}"))
}

/// Creates `dir`, a [`socket_dir`], if it is missing, and refuses it unless
/// only organismd's user can enter it and no other user can put another in
/// its place.
pub fn ensure_socket_dir(dir: &Path) -> anyhow::Result<()> {
    const WHAT: &str = "the tailscaled socket directory";
    let parent = dir
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty())
        .unwrap_or(Path::new("."));
    std::fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(parent)
        .with_context(|| {
            format!(
                "create {} for {WHAT}; set XDG_RUNTIME_DIR to a directory organismd's user can write",
                parent.display()
            )
        })?;
    let metadata =
        std::fs::metadata(parent).with_context(|| format!("inspect {}", parent.display()))?;
    let mode = metadata.mode() & 0o7777;
    // Whoever may write `parent` can rename `dir` away, unless `parent` is
    // sticky; its owner always can.
    if mode & 0o022 != 0 && mode & 0o1000 == 0 {
        bail!(
            "refusing {WHAT} {}: other users can replace it, since {} has mode {mode:04o}; set XDG_RUNTIME_DIR to a directory only organismd's user can write",
            dir.display(),
            parent.display()
        );
    }
    if metadata.uid() != 0 {
        check_owned_by_us(
            &metadata,
            &format!(
                "{}, which would hold {WHAT} {}",
                parent.display(),
                dir.display()
            ),
        )?;
    }
    ensure_private_dir(WHAT, dir)
}

/// `tailscaled`'s LocalAPI socket in [`socket_dir`], refused when its path
/// would overflow `sun_path`.
pub fn socket_path(data_dir: &Path) -> anyhow::Result<PathBuf> {
    let path = socket_dir(data_dir).join("tailscaled.sock");
    check_socket_length(&path)?;
    Ok(path)
}

/// The LocalAPI socket of the machine of App `app`, in a directory of its own
/// in [`socket_dir`], which the Sandbox grants that App's Outbound filter: a
/// grant on the socket itself would end with the `tailscaled` that made it.
/// Named by a hash, so an App name of any length gives a path of the same
/// length.
fn machine_socket_path(data_dir: &Path, app: &str) -> PathBuf {
    let hash = crate::token::hex(&Sha256::digest(app)[..8]);
    socket_dir(data_dir).join(format!("app-{hash}")).join("s")
}

/// Refuses a data directory whose App machines' sockets would overflow
/// `sun_path`.
pub fn check_machine_sockets(data_dir: &Path) -> anyhow::Result<()> {
    check_socket_length(&machine_socket_path(data_dir, ""))
}

/// Refuses a socket path that would overflow `sun_path`.
fn check_socket_length(path: &Path) -> anyhow::Result<()> {
    // SAFETY: sockaddr_un is plain old data, valid when zeroed.
    let address: libc::sockaddr_un = unsafe { std::mem::zeroed() };
    // One byte goes to the terminating NUL.
    let limit = address.sun_path.len() - 1;
    let length = path.as_os_str().len();
    if length > limit {
        bail!(
            "refusing the tailscaled socket {}: it is {length} bytes, but a Unix socket path may have at most {limit}; set XDG_RUNTIME_DIR to a shorter directory",
            path.display()
        );
    }
    Ok(())
}

/// The node as status reports it.
#[derive(Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct TailscaleView {
    /// Whether organismd runs a tailnet node.
    pub enabled: bool,
    /// `tailscaled`'s backend state, such as `NeedsLogin` or `Running`, or
    /// `null` when it can't be read.
    pub state: Option<String>,
    /// The node's MagicDNS name, without the trailing dot.
    pub dns_name: Option<String>,
    /// The tailnet's MagicDNS suffix, kept from the last read.
    pub magic_dns_suffix: Option<String>,
    pub tags: Vec<String>,
    /// Whether each new App gets a machine of its own (ADR 0035). Its presence
    /// tells a deploy that a Commit may set `appTags`.
    pub app_machines: bool,
    /// The running `tailscaled`'s process id.
    pub pid: Option<u32>,
    /// How often `tailscaled` exited on its own and was started again.
    pub restarts: u32,
    /// The latest join failure, exit, or read error.
    pub error: Option<String>,
    /// The API Service, when `apiService` is set.
    pub api_service: Option<ServiceView>,
}

impl TailscaleView {
    pub fn disabled() -> Self {
        Self {
            enabled: false,
            state: None,
            dns_name: None,
            magic_dns_suffix: None,
            tags: Vec::new(),
            app_machines: false,
            pid: None,
            restarts: 0,
            error: None,
            api_service: None,
        }
    }
}

/// Where an App's Tailscale Service stands.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub enum ServiceState {
    /// Not yet defined since the node joined.
    Defining,
    /// Defined, served and advertised, but the node isn't approved to host
    /// it yet.
    AwaitingApproval,
    /// Approved: the node hosts it.
    Serving,
    /// A service of its name exists that organismd didn't define; it is
    /// left alone, neither changed, served, advertised nor deleted.
    Conflict,
    /// The latest pass failed for it, and is retried.
    Error,
}

/// An App's Tailscale Service as its view reports it. In-memory
/// diagnostics only, never written to the Registry.
#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ServiceView {
    /// The service's name, `svc:<app>`.
    pub service: String,
    /// `https://<app>.<MagicDNS suffix>`, once the node knows its suffix.
    pub url: Option<String>,
    pub state: ServiceState,
    /// Why the service is in conflict or failed, when it is.
    pub error: Option<String>,
}

/// What organismd remembers between reads of a node.
#[derive(Default)]
struct NodeDiagnostics {
    pid: Option<u32>,
    restarts: u32,
    error: Option<String>,
    magic_dns_suffix: Option<String>,
}

/// The machines organismd runs: each App's by its name, the shared node under
/// `None`.
type Hosted = BTreeMap<Option<String>, HostedMachine>;

/// Where the services stand.
#[derive(Default)]
struct Diagnostics {
    /// Each live App's service state and its latest error, by App name.
    services: BTreeMap<String, (ServiceState, Option<String>)>,
    /// The API Service's state and its latest error, once a pass reached it.
    api_service: Option<(ServiceState, Option<String>)>,
}

/// Decides which failures are worth a log line: a changed cause at once,
/// and a cause that keeps repeating only on power-of-two attempts.
#[derive(Default)]
struct Repeats {
    cause: Option<String>,
    count: u64,
}

impl Repeats {
    /// Counts a failure from `cause`, returning whether to log it.
    fn report(&mut self, cause: &str) -> bool {
        if self.cause.as_deref() != Some(cause) {
            self.cause = Some(cause.to_string());
            self.count = 0;
        }
        self.count += 1;
        self.count.is_power_of_two()
    }
}

/// How one reconcile pass ended.
enum Pass {
    /// The node needs to join the tailnet again.
    Rejoin,
    /// The services are in place, but for the definitions that `failed`;
    /// `awaiting` when one is still waiting on approval, and `defined` when
    /// the pass defined one.
    Applied {
        awaiting: bool,
        defined: bool,
        failed: Vec<String>,
    },
}

/// The live Apps by name, each with what its service needs, and the Apps
/// being deleted, whose services drain.
pub type Apps = BTreeMap<String, AppService>;

const WORKER_ACCESS_CAP: &str = "organism.dev/cap/access";

/// One Tailscale Service of an App.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ServiceExposure {
    /// The Service's label, `svc:<label>`: a Worker's script name, or a
    /// legacy record's App or Worker Service name.
    pub label: String,
    /// The tags it carries when it sets its own; `None` for the
    /// Organism's service tags.
    pub tags: Option<Vec<String>>,
}

/// A Tailscale Service of an App and where it leads.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ServedService {
    pub exposure: ServiceExposure,
    /// The loopback port of the App's Instance Serve proxies to: the
    /// listener of this address, or else the Instance's public port.
    pub port: u16,
    /// Whether a Worker this port leads to needs Access grant evidence. The
    /// public port leads to every Worker of the App: Serve selects a Service
    /// before the router selects a Worker.
    pub accept_access_cap: bool,
}

/// An App's services as the supervisor hands them over.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AppService {
    /// Its services: the App's own, labelled with its name, and its Worker
    /// Services'.
    pub services: Vec<ServedService>,
    /// The App is being deleted: its service is no longer defined, but the
    /// node keeps whatever it already advertises and serves for it, so the
    /// Instance finishes the requests it accepted and its clients receive them,
    /// until [`Tailscaled::remove_services`] clears it.
    pub draining: bool,
}

impl AppService {
    /// The labels of the App's services.
    fn labels(&self) -> impl Iterator<Item = &str> {
        (self.services.iter()).map(|service| service.exposure.label.as_str())
    }
}

impl ServedService {
    fn proxy(&self) -> ProxyTarget {
        ProxyTarget {
            address: SocketAddr::from((Ipv4Addr::LOCALHOST, self.port)),
            accept_access_cap: self.accept_access_cap,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct ProxyTarget {
    address: SocketAddr,
    accept_access_cap: bool,
}

/// The ports Serve proxies to, as far as organismd knows.
#[derive(Default)]
struct Served {
    /// Whether the serve config was read since organismd started. Until then
    /// the node may still serve what an earlier organismd left.
    known: bool,
    /// The port of each service, by label, as the last pass that reached the
    /// serve config left it.
    ports: BTreeMap<String, u16>,
    /// Further ports it may proxy to, each with the service that may lead
    /// there: those of a write without an answer yet, and those of an Instance
    /// that stopped before Serve was seen to leave it, whose public port, any
    /// service's, comes without one. The next pass that reaches the serve
    /// config settles them.
    doubtful: BTreeSet<(u16, Option<String>)>,
    /// A machine may proxy to a port that isn't in `doubtful`, since the list
    /// an earlier organismd kept is missing or doesn't read.
    unlisted: bool,
}

impl Served {
    fn any(&self, ports: &[u16]) -> bool {
        self.all().any(|port| ports.contains(&port))
    }

    fn all(&self) -> impl Iterator<Item = u16> {
        self.leads().map(|(port, _)| port)
    }

    /// Each port with the service that leads there, or may, when it is known.
    fn leads(&self) -> impl Iterator<Item = (u16, Option<&str>)> {
        let doubtful = (self.doubtful.iter()).map(|(port, label)| (*port, label.as_deref()));
        (self.ports.iter())
            .map(|(label, port)| (*port, Some(label.as_str())))
            .chain(doubtful)
    }
}

/// A service a pass keeps in place: an App's, or the API Service.
struct Target {
    /// Whether it is the API Service rather than an App's.
    api: bool,
    /// Whether it is one of an App's Worker Services, which a pass deletes
    /// once the App drops it.
    worker: bool,
    tags: Vec<String>,
    /// Its ownership marker, the `comment` organismd defines it with.
    marker: String,
    /// Where Serve proxies its requests.
    proxy: ProxyTarget,
}

/// organismd's Tailnet node, which hosts the Apps' Services, and the machine
/// of each App that has one.
pub struct Tailscaled {
    config: TailscaleConfig,
    /// The Organism's id, which each service's ownership marker names.
    organism_id: String,
    data_dir: PathBuf,
    node: Node,
    diagnostics: Mutex<Diagnostics>,
    /// The live Apps, each of which gets a service, with the tags each App
    /// sets for it; `None` until the supervisor first sets them, once the
    /// Registry is restored, so a starting daemon never mistakes "not
    /// restored yet" for "no Apps" and tears down the services the node
    /// still serves.
    services: watch::Sender<Option<Apps>>,
    /// The tailnet's MagicDNS suffix, once the node knows it, for the Apps'
    /// Outbound filters.
    suffix: watch::Sender<Option<String>>,
    /// For the filters too.
    hosted: Arc<watch::Sender<Hosted>>,
    machines: Mutex<Machines>,
    /// The sealed copies of the machines' identities, once organismd holds the
    /// Bucket lease.
    copies: OnceLock<Copies>,
    /// The TCP API's bound address, which the API Service proxies to.
    api_listen: OnceLock<SocketAddr>,
}

impl Tailscaled {
    pub fn new(
        config: TailscaleConfig,
        data_dir: &Path,
        socket: PathBuf,
        secret: Secret,
        organism_id: String,
    ) -> anyhow::Result<Self> {
        let http = reqwest::Client::builder()
            .timeout(Duration::from_secs(30))
            .build()
            .context("build the Tailscale API client")?;
        let api = Arc::new(Api {
            http,
            base: config.api_url.trim_end_matches('/').to_string(),
            secret,
            token: Mutex::new(None),
        });
        let join = Join {
            hostname: config.hostname.clone(),
            tags: Mutex::new(config.tags.clone()),
            refused: Vec::new(),
            ephemeral: false,
            port: config.port,
            portable: false,
        };
        let hosted = Arc::new(watch::Sender::new(Hosted::new()));
        let state_dir = data_dir.join("tailscale");
        let account = Arc::new(Account::new(&state_dir));
        Ok(Self {
            config,
            organism_id,
            data_dir: data_dir.to_path_buf(),
            node: Node::new(None, join, state_dir, account, socket, api, hosted.clone()),
            hosted,
            diagnostics: Mutex::default(),
            services: watch::channel(None).0,
            suffix: watch::channel(None).0,
            machines: Mutex::default(),
            copies: OnceLock::new(),
            api_listen: OnceLock::new(),
        })
    }

    /// Keeps the machines' identities in `copies` too. Call it once organismd
    /// holds the Bucket lease, before any machine is handed over.
    pub fn keep_copies(&self, copies: Copies) {
        let _ = self.copies.set(copies);
    }

    fn copies(&self) -> anyhow::Result<&Copies> {
        (self.copies.get())
            .context("machines are copied only once organismd holds the Bucket lease")
    }

    /// Starts supervising the Tailnet node's `tailscaled`: it is spawned,
    /// joined, and started again with backoff whenever it exits on its own.
    pub fn start(self: &Arc<Self>) {
        let tailscaled = self.clone();
        let task = tokio::spawn(async move { tailscaled.node.supervise(&*tailscaled).await });
        *self.node.task.lock().unwrap() = Some(task);
    }

    /// Has the API Service, when `apiService` is set, proxy to the TCP API
    /// bound at `address`. Call it before [`Self::start`].
    pub fn serve_api(&self, address: SocketAddr) {
        let _ = self.api_listen.set(address);
    }

    /// The name no App may take, since the API Service has it.
    pub fn api_service(&self) -> Option<&str> {
        self.config.api_service.as_deref()
    }

    /// The first of `tags` no App's machine may have
    /// ([`TailscaleConfig::own_tag`]).
    pub fn own_tag<'a>(&self, tags: &'a [String]) -> Option<&'a str> {
        self.config.own_tag(tags)
    }

    /// The Tailnet node's own hostname.
    pub fn hostname(&self) -> &str {
        &self.config.hostname
    }

    /// Sets the live Apps, each of which gets a service carrying the App's
    /// own tags, or else the configured `serviceTags`, and proxying to its
    /// Instance's port; the reconcile takes them up at once.
    pub fn set_services(&self, apps: Apps) {
        self.services.send_if_modified(|current| {
            let changed = current.as_ref() != Some(&apps);
            *current = Some(apps);
            changed
        });
    }

    /// Waits, up to `timeout`, until Serve proxies neither to the `public` port
    /// of an Instance of `app` nor to any of its `addresses`, each the port of
    /// the Worker it names, on the shared node or the App's machine, as once a
    /// pass of each takes up the new Instance's ports; returns whether it did.
    /// A port is one Instance's while that Instance runs, so no other App's
    /// service or machine can hold it.
    pub async fn unserved(
        &self,
        app: &str,
        public: u16,
        addresses: &[(String, u16)],
        timeout: Duration,
    ) -> bool {
        let machine = self.machine(app);
        let services = self.node.unserved(public, addresses, timeout);
        let (services, machine) = tokio::join!(services, async {
            match &machine {
                Some(machine) => machine.node.unserved(public, addresses, timeout).await,
                None => true,
            }
        });
        services && machine
    }

    /// Every port Serve proxies to, or may, on the shared node or a machine,
    /// with the one each machine is yet to serve: a deleted App's keeps it
    /// until it is logged out.
    pub fn proxied(&self) -> BTreeSet<u16> {
        let mut proxied = self.node.proxied();
        for machine in self.machines.lock().unwrap().running.values() {
            proxied.extend(machine.node.proxied());
            proxied.extend(machine.target_port());
        }
        proxied
    }

    /// Whether a machine may lead to a port that [`Self::proxied`] doesn't
    /// list, as it may until its first pass when its list was lost.
    pub fn proxies_unlisted(&self) -> bool {
        (self.machines.lock().unwrap().running.values())
            .any(|machine| machine.node.served.borrow().unlisted)
    }

    /// Whether the shared node or a machine leads another Worker's address
    /// than `label`'s to `port`, or may.
    pub fn leads_another(&self, label: &str, port: u16) -> bool {
        self.node.leads_another(label, port)
            || (self.machines.lock().unwrap().running.values())
                .any(|machine| machine.node.leads_another(label, port))
    }

    /// The node's state and the last error of App `app`'s services `labels`,
    /// a failure of the node included, and of its machine, for a refusal they
    /// are the cause of. Never the node's own last error: it may name other
    /// Apps' services, and a deploy token reads the refusal.
    pub async fn cause(&self, app: &str, labels: &[&str]) -> String {
        let state = match self.view().await.state {
            Some(state) => format!("the tailnet node is {state}"),
            None => "the tailnet node doesn't answer".to_string(),
        };
        let error = (labels.iter()).find_map(|label| self.service(label).error);
        let services = match error {
            Some(error) => format!("{state}, and the App's services last failed with: {error}"),
            None => format!("{state}, and has reported no error for the App's services yet"),
        };
        let Some(machine) = self.machine(app) else {
            return services;
        };
        let error = machine.node.diagnostics.lock().unwrap().error.clone();
        match error {
            Some(error) => format!("{services}; the App's machine last failed with: {error}"),
            None => format!("{services}; the App's machine has reported no error"),
        }
    }

    /// The tailnet's MagicDNS suffix, as the node last reported it.
    pub fn suffix(&self) -> watch::Receiver<Option<String>> {
        self.suffix.subscribe()
    }

    /// The machines organismd runs, as their `tailscaled`s last reported them.
    pub fn hosted(&self) -> watch::Receiver<Hosted> {
        self.hosted.subscribe()
    }

    /// The LocalAPI socket of App `app`'s machine, resolved, whose directory
    /// now exists whether or not the machine runs.
    pub fn machine_socket(&self, app: &str) -> anyhow::Result<PathBuf> {
        let socket = machine_socket_path(&self.data_dir, app);
        let dir = socket.parent().expect("a directory of its own");
        ensure_socket_dir(dir)?;
        Ok(dir.canonicalize()?.join("s"))
    }

    fn learn_suffix(&self, suffix: &str) {
        self.suffix.send_if_modified(|known| {
            let changed = known.as_deref() != Some(suffix);
            *known = Some(suffix.to_string());
            changed
        });
    }

    /// Wakes `changed` whenever a service's or a machine's state changes.
    pub fn notify(&self, changed: Arc<Notify>) {
        let _ = self.node.changed.set(changed);
    }

    /// The service `label` of a live App, its own or a Worker Service, as
    /// its view reports it. Until the supervisor first sets the live Apps,
    /// once the Registry is restored, nothing is reconciled, and the view
    /// says so.
    pub fn service(&self, label: &str) -> ServiceView {
        let recorded = (self.diagnostics.lock().unwrap().services.get(label)).cloned();
        self.service_view(label, recorded)
    }

    /// The service `label` as status reports it, from its `recorded` state.
    fn service_view(
        &self,
        label: &str,
        recorded: Option<(ServiceState, Option<String>)>,
    ) -> ServiceView {
        let (state, error) = recorded.unwrap_or_else(|| {
            let waiting = self.services.borrow().is_none().then(|| {
                "waiting for organismd to restore the Apps before defining services".to_string()
            });
            (ServiceState::Defining, waiting)
        });
        let node = self.node.diagnostics.lock().unwrap();
        ServiceView {
            service: service_name(label),
            url: (node.magic_dns_suffix.as_ref()).map(|suffix| format!("https://{label}.{suffix}")),
            state,
            error,
        }
    }

    /// Records the state of the service `label`, the API Service when `api`
    /// and else the App `label`'s, logging when it starts to wait on
    /// approval, serves, or meets a conflict.
    fn record_service(&self, label: &str, api: bool, state: ServiceState, error: Option<String>) {
        let previous = {
            let mut diagnostics = self.diagnostics.lock().unwrap();
            let entry = (state, error.clone());
            match api {
                true => diagnostics.api_service.replace(entry),
                false => diagnostics.services.insert(label.to_string(), entry),
            }
        };
        if previous.as_ref() == Some(&(state, error.clone())) {
            return;
        }
        if let Some(changed) = self.node.changed.get() {
            changed.notify_one();
        }
        if previous.map(|(previous, _)| previous) == Some(state) {
            return;
        }
        let name = service_name(label);
        match state {
            ServiceState::AwaitingApproval => {
                println!("organismd: Tailscale Service {name} awaits approval");
            }
            ServiceState::Serving => println!("organismd: Tailscale Service {name} is serving"),
            ServiceState::Conflict => {
                eprintln!("organismd: {}", error.as_deref().unwrap_or_default());
            }
            ServiceState::Defining | ServiceState::Error => {}
        }
    }

    /// Marks every one of `apps`' services and the API Service, but those
    /// in conflict, as failed with `error`.
    fn fail_services(&self, apps: &Apps, error: &str) {
        let conflict = |recorded: Option<&(ServiceState, Option<String>)>| {
            recorded.map(|(state, _)| *state) == Some(ServiceState::Conflict)
        };
        for label in apps.values().flat_map(AppService::labels) {
            let skip = conflict(self.diagnostics.lock().unwrap().services.get(label));
            if !skip {
                self.record_service(label, false, ServiceState::Error, Some(error.to_string()));
            }
        }
        if let Some(name) = self.api_service() {
            let skip = conflict(self.diagnostics.lock().unwrap().api_service.as_ref());
            if !skip {
                self.record_service(name, true, ServiceState::Error, Some(error.to_string()));
            }
        }
    }

    /// Stops serving and advertising every service of `app`, which is no
    /// longer live and whose Instance has stopped, and deletes their
    /// definitions: what a deleted App's cleanup does. A service organismd
    /// didn't define is left alone, and one that is already gone counts as
    /// deleted.
    pub async fn remove_services(&self, app: &str, labels: &[String]) -> anyhow::Result<()> {
        {
            let _writing = self.node.writes.lock().await;
            self.withdraw(labels).await?;
        }
        for label in labels {
            let marker = match label == app {
                true => ownership_marker(&self.organism_id, app),
                false => worker_service_marker(&self.organism_id, app, label),
            };
            self.delete_definition(label, &marker).await?;
        }
        Ok(())
    }

    /// Stops advertising and then serving the services `labels` on the shared
    /// node, leaving their definitions. Hold `writes`.
    async fn withdraw(&self, labels: &[String]) -> anyhow::Result<()> {
        let names: BTreeSet<String> = labels.iter().map(|label| service_name(label)).collect();
        // tailscaled may be starting along with organismd.
        self.node.settled_status().await?;
        let advertised = self.node.local.advertised().await?;
        if !advertised.is_disjoint(&names) {
            self.node
                .local
                .advertise(&advertised.difference(&names).cloned().collect())
                .await?;
        }
        let (_, current) = self.node.local.serve_config().await?;
        let served = (current.get("Services").and_then(Value::as_object))
            .is_some_and(|services| services.keys().any(|name| names.contains(name)));
        if served {
            let (etag, mut config) = self.node.closed_serve_config().await?;
            if let Some(services) = config.get_mut("Services").and_then(Value::as_object_mut) {
                services.retain(|name, _| !names.contains(name));
                if services.is_empty()
                    && let Some(config) = config.as_object_mut()
                {
                    config.remove("Services");
                }
            }
            self.node
                .local
                .set_serve_config(&config, etag.as_deref())
                .await?;
        }
        self.node.served.send_modify(|served| {
            served.ports.retain(|label, _| !labels.contains(label));
        });
        Ok(())
    }

    /// Frees `name` on the tailnet for the machine of `app` before it joins:
    /// withdraws the Service an App of this Organism had under it, then
    /// deletes its definition. No live App has that Service any more, since
    /// the Registry gives the name to `app`. Fails while another App's machine
    /// still has the name, and for a Service organismd didn't define.
    async fn free_name(&self, app: &str, name: &str) -> anyhow::Result<()> {
        let holder = (self.machines.lock().unwrap().running.iter())
            .find(|(other, machine)| *other != app && machine.name() == name)
            .map(|(other, _)| other.clone());
        if let Some(other) = holder {
            bail!("App {other}'s machine has the name {name} until it has left the tailnet");
        }
        // Waits for a pass that may still define it; later ones don't.
        let _writing = self.node.writes.lock().await;
        let Some(marker) = self.node.api.marker(name).await? else {
            return Ok(());
        };
        if !marker.starts_with(&app_marker_prefix(&self.organism_id)) {
            bail!(
                "{} is a Tailscale Service organismd didn't define for an App, so the machine can't have the name {name}; delete that Service or choose another name",
                service_name(name)
            );
        }
        self.withdraw(&[name.to_string()]).await?;
        self.delete_definition(name, &marker).await
    }

    /// Deletes the definition of the service `label`, unless organismd
    /// didn't define it with `marker`, logging what became of it.
    async fn delete_definition(&self, label: &str, marker: &str) -> anyhow::Result<()> {
        let name = service_name(label);
        match self.node.api.delete(label, marker).await? {
            Removal::Deleted => println!("organismd: deleted Tailscale Service {name}"),
            Removal::Absent => {}
            Removal::NotOurs => println!(
                "organismd: Tailscale Service {name} isn't organismd's; leaving it in place"
            ),
        }
        Ok(())
    }

    /// Drains every service, keeping their definitions, then stops
    /// every `tailscaled` gracefully and waits for it to exit. Call it once the
    /// Instances have stopped: until then every service stays advertised and
    /// served, so the tailnet's clients receive the responses to the
    /// requests the Instances finish while workerd turns new ones away with a 503.
    /// A fence during the drain kills `tailscaled` at once instead.
    pub async fn stop(&self) {
        let machines = self.close_machines();
        let stopping = machines.iter().map(|machine| machine.stop());
        tokio::join!(
            self.node.stop(self.drain()),
            futures::future::join_all(stopping)
        );
    }

    /// Stops serving and advertising every service, so a stopped node
    /// leaves no service behind it, and keeps every definition, so each
    /// service keeps its address when organismd starts again.
    async fn drain(&self) {
        // First, so no pass that starts after a running one serves again.
        self.node.draining.store(true, Ordering::SeqCst);
        let drained = tokio::time::timeout(DRAIN_TIMEOUT, async {
            let _writing = self.node.writes.lock().await;
            // Unadvertised first, so the tailnet stops sending requests
            // before Serve stops proxying them.
            self.unadvertise_all().await?;
            self.node.serve_nothing().await
        })
        .await
        .unwrap_or_else(|_| Err(anyhow::anyhow!("timed out after {DRAIN_TIMEOUT:?}")));
        match drained {
            Ok(()) => println!("organismd: drained the Tailscale Services"),
            Err(error) => eprintln!("organismd: drain the Tailscale Services: {error:#}"),
        }
    }

    /// Advertises no service. Hold `writes`.
    async fn unadvertise_all(&self) -> anyhow::Result<()> {
        let advertised = self.node.local.advertised().await?;
        if !advertised.is_empty() {
            self.node.local.advertise(&BTreeSet::new()).await?;
        }
        Ok(())
    }

    /// Kills every `tailscaled` at once, for when organismd loses the bucket.
    pub async fn kill(&self) {
        let machines = self.close_machines();
        let killing = machines.iter().map(|machine| machine.node.kill());
        tokio::join!(self.node.kill(), futures::future::join_all(killing));
    }

    /// The node as status reports it, read from `tailscaled` now.
    pub async fn view(&self) -> TailscaleView {
        let read = tokio::time::timeout(STATUS_TIMEOUT, self.node.status())
            .await
            .unwrap_or_else(|_| Err(anyhow::anyhow!("tailscaled didn't answer in time")));
        let mut diagnostics = self.node.diagnostics.lock().unwrap();
        let mut view = TailscaleView {
            enabled: true,
            app_machines: self.config.app_machines,
            pid: diagnostics.pid,
            restarts: diagnostics.restarts,
            error: diagnostics.error.clone(),
            ..TailscaleView::disabled()
        };
        match read {
            Ok(status) => {
                if !status.magic_dns_suffix.is_empty() {
                    diagnostics.magic_dns_suffix = Some(status.magic_dns_suffix.clone());
                    self.learn_suffix(&status.magic_dns_suffix);
                }
                view.state = Some(status.backend_state);
                if let Some(node) = status.self_node {
                    let name = node.dns_name.trim_end_matches('.');
                    view.dns_name = (!name.is_empty()).then(|| name.to_string());
                    view.tags = node.tags.unwrap_or_default();
                }
            }
            Err(error) => {
                if view.error.is_none() {
                    view.error = Some(format!("{error:#}"));
                }
            }
        }
        view.magic_dns_suffix = diagnostics.magic_dns_suffix.clone();
        // `service_view` reads the suffix itself.
        drop(diagnostics);
        view.api_service = self.api_service().map(|name| {
            let recorded = self.diagnostics.lock().unwrap().api_service.clone();
            self.service_view(name, recorded)
        });
        view
    }

    /// Reconciles the services whenever the live Apps change, retrying a
    /// failed pass with backoff and checking a good one again now and then,
    /// until the node needs a login. Waits for the first set of live Apps
    /// before touching anything.
    async fn keep_services(&self) {
        /// What a turn found while it held `writes`.
        enum Turn {
            /// A clean stop drained the services.
            Drained,
            /// The supervisor hasn't set the live Apps yet.
            Unset,
            /// A pass ran over these live Apps.
            Reconciled(Apps, anyhow::Result<Pass>),
        }

        let mut services = self.services.subscribe();
        let mut backoff = Backoff::default();
        let mut repeats = Repeats::default();
        let mut approval = APPROVAL_INTERVAL;
        // Per join, so a node that joined again defines every service anew.
        let mut defined = BTreeMap::new();
        // The Worker Services seen since organismd started, with their
        // markers, so one its App drops is deleted.
        let mut workers = BTreeMap::new();
        loop {
            let turn = {
                let _writing = self.node.writes.lock().await;
                if self.node.draining.load(Ordering::SeqCst) {
                    Turn::Drained
                } else {
                    let apps = services.borrow_and_update().clone();
                    match apps {
                        None => Turn::Unset,
                        Some(apps) => {
                            let reconciled =
                                self.reconcile(&apps, &mut defined, &mut workers).await;
                            Turn::Reconciled(apps, reconciled)
                        }
                    }
                }
            };
            let (apps, reconciled) = match turn {
                // The stop that drained the services ends tailscaled.
                Turn::Drained => return std::future::pending().await,
                Turn::Unset => {
                    if services.changed().await.is_err() {
                        return;
                    }
                    continue;
                }
                Turn::Reconciled(apps, reconciled) => (apps, reconciled),
            };
            let applied = match reconciled {
                Ok(Pass::Rejoin) => return,
                Ok(Pass::Applied {
                    awaiting,
                    defined: fresh,
                    failed,
                }) if failed.is_empty() => Ok((awaiting, fresh)),
                Ok(Pass::Applied { failed, .. }) => Err(failed.join("; ")),
                Err(error) => {
                    let cause = format!("{error:#}");
                    self.fail_services(&apps, &cause);
                    Err(cause)
                }
            };
            let delay = match applied {
                Ok((awaiting, fresh)) => {
                    backoff = Backoff::default();
                    repeats = Repeats::default();
                    self.node.record_error(None);
                    // A fresh definition is when approval is likely to come.
                    if fresh {
                        approval = APPROVAL_INTERVAL;
                    }
                    if !awaiting {
                        RECHECK_INTERVAL
                    } else {
                        let delay = approval;
                        approval = (approval * 2).min(RECHECK_INTERVAL);
                        delay
                    }
                }
                Err(cause) => self.node.retry(
                    &mut backoff,
                    &mut repeats,
                    "serve the Apps on the tailnet",
                    &cause,
                ),
            };
            tokio::select! {
                () = tokio::time::sleep(delay) => {}
                changed = services.changed() => {
                    if changed.is_err() {
                        return;
                    }
                    approval = APPROVAL_INTERVAL;
                }
            }
        }
    }

    /// One pass: makes sure each live App's service is defined with its
    /// tags (once per join and whenever its tags change, and checked again
    /// each pass until it is approved, should its definition have gone),
    /// stops advertising what is going away, serves exactly the defined
    /// services (and keeps advertising and serving a draining App's while
    /// its Instance stops), and then advertises them, again whenever one is not yet
    /// approved, since the node never re-checks a definition on its own. An
    /// App whose definition fails is neither served nor advertised, one
    /// already defined with other tags included, and is retried; one in
    /// conflict is left alone. Records each App's service state; a
    /// failure of the node itself fails the whole pass. The API Service is
    /// kept the same way, unless an App holds its name. A Worker Service in
    /// `workers` that is no longer a target, and isn't draining, has its
    /// definition deleted once it is neither served nor advertised.
    async fn reconcile(
        &self,
        apps: &Apps,
        defined: &mut BTreeMap<String, Vec<String>>,
        workers: &mut BTreeMap<String, String>,
    ) -> anyhow::Result<Pass> {
        let status = self.node.status().await?;
        match status.backend_state.as_str() {
            "Running" => {}
            "NeedsLogin" | "Stopped" => return Ok(Pass::Rejoin),
            other => bail!("tailscaled is {other}"),
        }
        let approved = status.approved_services();
        let suffix = status.magic_dns_suffix;
        if suffix.is_empty() {
            bail!("the node has no MagicDNS suffix yet");
        }
        // Defining the services can take long, and until the write below the
        // node serves what an earlier organismd left.
        if !self.node.served.borrow().known {
            let (_, config) = self.node.local.serve_config().await?;
            self.node.served.send_modify(|served| {
                served.ports = proxied_ports(&config);
                served.known = true;
            });
        }
        {
            self.node.diagnostics.lock().unwrap().magic_dns_suffix = Some(suffix.clone());
            let mut diagnostics = self.diagnostics.lock().unwrap();
            self.learn_suffix(&suffix);
            let live: BTreeSet<&str> = (apps.iter())
                .filter(|(_, service)| !service.draining)
                .flat_map(|(_, service)| service.labels())
                .collect();
            diagnostics
                .services
                .retain(|label, _| live.contains(label.as_str()));
        }

        let mut targets = self.targets(apps);
        // A machine that is leaving keeps its name until the tailnet has
        // dropped it; `rename_machine` then wakes the next pass.
        let machines = self.machine_names();
        targets.retain(|label, target| {
            let free = !machines.contains(label);
            if !free {
                // No App may take the API Service's name, unless it had it first.
                let (state, why) = match target.api {
                    true => (
                        ServiceState::Conflict,
                        format!("an App's machine has the API Service's name, {label}; rename one of them"),
                    ),
                    false => (
                        ServiceState::Defining,
                        format!("waiting for the machine named {label} to leave the tailnet"),
                    ),
                };
                self.record_service(label, target.api, state, Some(why));
            }
            free
        });
        defined.retain(|label, _| targets.contains_key(label));
        let (mut failed, fresh) = self.define(&targets, &approved, defined).await;
        // The existing Serve targets of the Apps being deleted, by label.
        let draining: BTreeMap<&str, ProxyTarget> = (apps.iter())
            .filter(|(_, service)| service.draining)
            .flat_map(|(_, service)| &service.services)
            .map(|service| (service.exposure.label.as_str(), service.proxy()))
            .filter(|(label, _)| !targets.contains_key(*label))
            .collect();
        let awaiting = self
            .advertise_and_serve(&targets, defined, &draining, &approved, &suffix)
            .await?;
        // Neither served nor advertised any more, so only its definition is
        // left of a Worker Service its App dropped.
        (workers).extend(
            (targets.iter())
                .filter(|(_, target)| target.worker)
                .map(|(label, target)| (label.clone(), target.marker.clone())),
        );
        let retired: Vec<(String, String)> = (workers.iter())
            .filter(|(label, _)| {
                !targets.contains_key(*label) && !draining.contains_key(label.as_str())
            })
            .map(|(label, marker)| (label.clone(), marker.clone()))
            .collect();
        for (label, marker) in retired {
            match self.delete_definition(&label, &marker).await {
                Ok(()) => {
                    workers.remove(&label);
                }
                Err(error) => {
                    failed.insert(label, format!("{error:#}"));
                }
            }
        }
        for label in defined.keys().filter(|label| !failed.contains_key(*label)) {
            let state = match approved.contains(&service_name(label)) {
                true => ServiceState::Serving,
                false => ServiceState::AwaitingApproval,
            };
            self.record_service(label, targets[label].api, state, None);
        }
        Ok(Pass::Applied {
            awaiting,
            defined: fresh,
            failed: failed.into_values().collect(),
        })
    }

    /// The services a pass keeps in place, by label: each live App's but
    /// those draining, and the API Service unless an App holds its name,
    /// which is recorded as a conflict.
    fn targets(&self, apps: &Apps) -> BTreeMap<String, Target> {
        let mut targets: BTreeMap<String, Target> = apps
            .iter()
            .filter(|(_, service)| !service.draining)
            .flat_map(|(app, service)| {
                service.services.iter().map(move |service| {
                    let ServiceExposure { label, tags } = &service.exposure;
                    let worker = label != app;
                    let target = Target {
                        api: false,
                        worker,
                        tags: (tags.clone()).unwrap_or_else(|| self.config.service_tags.clone()),
                        marker: match worker {
                            true => worker_service_marker(&self.organism_id, app, label),
                            false => ownership_marker(&self.organism_id, app),
                        },
                        proxy: service.proxy(),
                    };
                    (label.to_string(), target)
                })
            })
            .collect();
        if let Some(name) = self.api_service()
            && let Some(tags) = &self.config.api_service_tags
            && let Some(&listen) = self.api_listen.get()
        {
            match targets.contains_key(name) {
                // Only an App restored from before apiService was set.
                true => self.record_service(
                    name,
                    true,
                    ServiceState::Conflict,
                    Some(format!(
                        "App {name} holds the API Service's name, {}; rename one of them",
                        service_name(name)
                    )),
                ),
                false => {
                    let target = Target {
                        api: true,
                        worker: false,
                        tags: tags.clone(),
                        marker: api_ownership_marker(&self.organism_id),
                        proxy: ProxyTarget {
                            address: listen,
                            accept_access_cap: false,
                        },
                    };
                    targets.insert(name.to_string(), target);
                }
            }
        }
        targets
    }

    /// Defines each of `targets` not yet `defined` with its tags, or not
    /// yet `approved`, recording each it defines in `defined` and dropping
    /// each in conflict from it. Returns the error of each whose definition
    /// failed, by label, and whether it defined any.
    async fn define(
        &self,
        targets: &BTreeMap<String, Target>,
        approved: &BTreeSet<String>,
        defined: &mut BTreeMap<String, Vec<String>>,
    ) -> (BTreeMap<String, String>, bool) {
        let mut failed = BTreeMap::new();
        let mut fresh = false;
        for (label, target) in targets {
            let current = defined.get(label) == Some(&target.tags);
            if current && approved.contains(&service_name(label)) {
                continue;
            }
            match (self.node.api)
                .ensure(label, &target.marker, &target.tags, !current)
                .await
            {
                Ok(Definition::Defined) => {
                    println!(
                        "organismd: defined Tailscale Service {} with {}",
                        service_name(label),
                        target.tags.join(", ")
                    );
                    defined.insert(label.clone(), target.tags.clone());
                    fresh = true;
                }
                Ok(Definition::Present) => {}
                Ok(Definition::Conflict(why)) => {
                    defined.remove(label);
                    self.record_service(label, target.api, ServiceState::Conflict, Some(why));
                }
                Err(error) => {
                    // Tailscale may hold the old tags or, should only its
                    // answer have been lost, the new ones: neither is known
                    // to be what the deployer asked for, so withdraw the
                    // service and define it anew on the next pass.
                    if !current {
                        defined.remove(label);
                    }
                    let error = format!("{error:#}");
                    self.record_service(
                        label,
                        target.api,
                        ServiceState::Error,
                        Some(error.clone()),
                    );
                    failed.insert(label.clone(), error);
                }
            }
        }
        (failed, fresh)
    }

    /// Stops advertising what is going, serves exactly the `defined`
    /// services, and the `draining` Apps' it already serves, then advertises
    /// them, again whenever one is not yet `approved`. Returns whether one
    /// awaits approval.
    async fn advertise_and_serve(
        &self,
        targets: &BTreeMap<String, Target>,
        defined: &BTreeMap<String, Vec<String>>,
        draining: &BTreeMap<&str, ProxyTarget>,
        approved: &BTreeSet<String>,
        suffix: &str,
    ) -> anyhow::Result<bool> {
        let advertised = self.node.local.advertised().await?;
        // A draining App's Instance is finishing the requests the tailnet sent
        // it and turning new ones away with workerd's 503: keep advertising
        // it, since unadvertising drops its established connections, but
        // never advertise it anew, so once its removal unadvertises it no
        // pass brings it back.
        let held = (draining.keys())
            .map(|app| service_name(app))
            .filter(|name| advertised.contains(name));
        let wanted: BTreeSet<String> = (defined.keys())
            .map(|label| service_name(label))
            .chain(held)
            .collect();
        let kept: BTreeSet<String> = advertised.intersection(&wanted).cloned().collect();
        if kept != advertised {
            self.node.local.advertise(&kept).await?;
        }
        let (etag, current) = self.node.closed_serve_config().await?;
        let served = |label: &str| {
            (current.get("Services"))
                .and_then(|services| services.get(service_name(label)))
                .is_some()
        };
        // Likewise keep serving a draining App, but never serve it anew.
        let still_served = (draining.iter())
            .filter(|(app, _)| served(app))
            .map(|(app, target)| (app.to_string(), *target));
        let proxies: BTreeMap<String, ProxyTarget> = defined
            .keys()
            .map(|label| (label.clone(), targets[label].proxy))
            .chain(still_served)
            .collect();
        let config = serve_config(&proxies, suffix);
        let ports: BTreeMap<String, u16> = (proxies.iter())
            .map(|(label, proxy)| (label.clone(), proxy.address.port()))
            .collect();
        self.node.serve((etag, current), config, ports).await?;
        let awaiting = (defined.keys()).any(|label| !approved.contains(&service_name(label)));
        if kept != wanted || awaiting {
            self.node.local.advertise(&wanted).await?;
        }
        if kept != wanted {
            println!(
                "organismd: advertising {}",
                wanted.iter().cloned().collect::<Vec<_>>().join(", ")
            );
        }
        Ok(awaiting)
    }
}

impl Keeper for Tailscaled {
    /// The first pass reads what the node still serves, and keeps it.
    async fn prepare(&self) -> anyhow::Result<()> {
        Ok(())
    }

    /// Its name is the config's, which no App may take.
    async fn free_name(&self) -> anyhow::Result<()> {
        Ok(())
    }

    async fn joined(&self) -> anyhow::Result<()> {
        let _writing = self.node.writes.lock().await;
        (self.node.closed_serve_config().await).context("close the node's ports to the tailnet")?;
        Ok(())
    }

    async fn keep(&self) -> anyhow::Result<()> {
        self.keep_services().await;
        Ok(())
    }

    /// It never logs out.
    async fn giving_up(
        &self,
        logout: impl Future<Output = anyhow::Result<()>> + Send,
    ) -> anyhow::Result<()> {
        logout.await
    }

    /// The live Apps' services can't be served off the tailnet.
    fn off_tailnet(&self, error: &str) {
        let apps = self.services.borrow().clone();
        if let Some(apps) = apps {
            self.fail_services(&apps, error);
        }
    }
}

/// What a supervised `tailscaled` serves once it is on the tailnet.
trait Keeper: Send + Sync {
    /// Readies what an earlier organismd left on the node, as soon as its
    /// `tailscaled` answers, whatever its state, before it joins the tailnet.
    /// A `tailscaled` it fails for is stopped and started again with backoff.
    fn prepare(&self) -> impl Future<Output = anyhow::Result<()>> + Send;
    /// Frees the node's name on the tailnet before it logs in.
    fn free_name(&self) -> impl Future<Output = anyhow::Result<()>> + Send;
    /// Readies the node once it is on the tailnet, which is part of joining.
    fn joined(&self) -> impl Future<Output = anyhow::Result<()>> + Send;
    /// Keeps what the node serves in place until it needs to join the
    /// tailnet again. It fails when `tailscaled` must start again first.
    fn keep(&self) -> impl Future<Output = anyhow::Result<()>> + Send;
    /// Readies what depends on the node's device for its `logout`, then runs
    /// that.
    fn giving_up(
        &self,
        logout: impl Future<Output = anyhow::Result<()>> + Send,
    ) -> impl Future<Output = anyhow::Result<()>> + Send;
    /// The node couldn't join the tailnet, for `error`.
    fn off_tailnet(&self, error: &str);
}

/// Marks a failure after which `tailscaled` must not go on running.
#[derive(Debug)]
enum Restart {
    /// Of [`Keeper::prepare`]: the node may let in what its `Keeper` has to
    /// keep out.
    Unprepared,
    /// Of [`Node::log_out`]: this `tailscaled` has dropped its key from
    /// memory, so only the next can log out.
    LoggingOut,
}

impl std::fmt::Display for Restart {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Self::Unprepared => "prepare the node",
            Self::LoggingOut => "log its old device out",
        })
    }
}

/// Exists in a node's state directory while it may be off the tailnet but
/// still logged in as its old device, which has to log out before it joins.
const LOGOUT_FILE: &str = "organismd-logging-out";

/// What [`LOGOUT_FILE`] holds once the node is to give its device up. Empty,
/// a node that turns out to be on the tailnet goes on as it is.
const LOGOUT_DUE: &[u8] = b"due";

/// How a node joins the tailnet.
struct Join {
    hostname: String,
    /// The tags it joins with. Only a machine's change, which then logs out
    /// and joins again ([`Node::retag`]).
    tags: Mutex<Vec<String>>,
    /// The tags it never logs in with: organismd's own, for a machine.
    refused: Vec<String>,
    /// Whether the tailnet forgets the node once it logs out or stays away.
    ephemeral: bool,
    /// `tailscaled`'s UDP port for peer traffic; 0 picks a random one.
    port: u16,
    /// Whether its identity must work on another host ([`PORTABLE`]).
    portable: bool,
}

/// Keeps `tailscaled` from tying its state to this host's TPM, which it
/// otherwise does where it can, and a copy would be worth nothing elsewhere.
const PORTABLE: [&str; 2] = ["--encrypt-state=false", "--hardware-attestation=false"];

impl Join {
    fn tags(&self) -> Vec<String> {
        self.tags.lock().unwrap().clone()
    }

    /// The first of `tags` it never logs in with.
    fn refused<'a>(&self, tags: &'a [String]) -> Option<&'a String> {
        (tags.iter())
            .find(|tag| (self.refused.iter()).any(|refused| refused.eq_ignore_ascii_case(tag)))
    }
}

/// One `tailscaled` organismd runs and supervises: the shared Tailnet
/// node's, or an App machine's.
struct Node {
    /// Its key in `hosted`.
    app: Option<String>,
    /// Where it tells its addresses.
    hosted: Arc<watch::Sender<Hosted>>,
    /// Leads its log lines: nothing for the shared node, else its App.
    who: String,
    /// Leads each line `tailscaled` itself prints.
    prefix: String,
    join: Join,
    state_dir: PathBuf,
    account: Arc<Account>,
    local: LocalApi,
    api: Arc<Api>,
    diagnostics: Mutex<NodeDiagnostics>,
    /// The ports Serve proxies to.
    served: watch::Sender<Served>,
    /// Held by whatever changes the serve config or advertised services: a
    /// reconcile pass, a removal, or the drain. A pass reads the live Apps
    /// under it, so once a deleting App is unpublished no pass serves it
    /// again after its removal.
    writes: tokio::sync::Mutex<()>,
    /// Set once a clean stop drains what it serves, or a delete logs it out;
    /// no pass runs after it.
    draining: AtomicBool,
    /// Held while the node logs in, to join or to change its tags. A delete
    /// takes it first: once the tailnet has the device, only the key its
    /// answer brings can log it out.
    joining: tokio::sync::Mutex<()>,
    /// Ends the joins and the passes for good, while `tailscaled` runs on, so
    /// nothing logs the node in again once a delete logs it out.
    leaving: CancellationToken,
    /// Woken whenever what status reports of it changes, so its subscribers
    /// see it without waiting for a sample.
    changed: OnceLock<Arc<Notify>>,
    /// Asks the supervision loop to stop `tailscaled` gracefully.
    stop: CancellationToken,
    /// Asks it to kill `tailscaled` at once.
    kill: CancellationToken,
    task: Mutex<Option<tokio::task::JoinHandle<()>>>,
}

impl Node {
    fn new(
        app: Option<&str>,
        join: Join,
        state_dir: PathBuf,
        account: Arc<Account>,
        socket: PathBuf,
        api: Arc<Api>,
        hosted: Arc<watch::Sender<Hosted>>,
    ) -> Self {
        let machine = HostedMachine {
            // As the calls name it.
            name: join.hostname.to_ascii_lowercase(),
            app: app.is_some(),
            addresses: Vec::new(),
        };
        let key = app.map(str::to_string);
        hosted.send_modify(|hosted| {
            hosted.insert(key.clone(), machine);
        });
        Self {
            app: key,
            hosted,
            who: app.map(|app| format!("App {app}: ")).unwrap_or_default(),
            prefix: match app {
                Some(app) => format!("tailscaled[{app}]:"),
                None => "tailscaled:".to_string(),
            },
            join,
            state_dir,
            account,
            local: LocalApi { socket },
            api,
            diagnostics: Mutex::default(),
            served: watch::channel(Served::default()).0,
            writes: tokio::sync::Mutex::new(()),
            draining: AtomicBool::new(false),
            joining: tokio::sync::Mutex::new(()),
            leaving: CancellationToken::new(),
            changed: OnceLock::new(),
            stop: CancellationToken::new(),
            kill: CancellationToken::new(),
            task: Mutex::new(None),
        }
    }

    /// Reads its status, and tells the filters its addresses.
    async fn status(&self) -> anyhow::Result<LocalStatus> {
        let status = self.local.status().await?;
        let addresses = (status.self_node.as_ref())
            .and_then(|node| node.addresses.clone())
            .unwrap_or_default();
        self.tell_addresses(addresses);
        Ok(status)
    }

    fn tell_addresses(&self, addresses: Vec<IpAddr>) {
        self.hosted.send_if_modified(|hosted| {
            let Some(machine) = hosted.get_mut(&self.app) else {
                return false;
            };
            let changed = machine.addresses != addresses;
            machine.addresses = addresses;
            changed
        });
    }

    /// Drains what the node serves with `drain`, then stops `tailscaled`
    /// gracefully and waits for it to exit. A fence during the drain kills
    /// it at once instead.
    async fn stop(&self, drain: impl Future<Output = ()>) {
        println!("organismd: {}stopping tailscaled", self.who);
        tokio::select! {
            () = drain => {}
            () = self.kill.cancelled() => {}
        }
        self.stop.cancel();
        self.finished().await;
    }

    /// Kills `tailscaled` at once.
    async fn kill(&self) {
        self.kill.cancel();
        self.finished().await;
    }

    async fn finished(&self) {
        let task = self.task.lock().unwrap().take();
        if let Some(task) = task {
            let _ = task.await;
        }
    }

    /// Serves nothing, with every port closed, for the node's next start too.
    /// Hold `writes`.
    async fn serve_nothing(&self) -> anyhow::Result<()> {
        let (etag, current) = self.close_ports(false).await?;
        let config = serve_config(&BTreeMap::new(), "");
        if current != config {
            self.local
                .set_serve_config(&config, etag.as_deref())
                .await?;
        }
        Ok(())
    }

    /// [`Self::close_ports`] for the shared node, which then lets peers in:
    /// its services are reached at their own addresses. Hold `writes`.
    async fn closed_serve_config(&self) -> anyhow::Result<(Option<String>, Value)> {
        let closed = self.close_ports(false).await?;
        self.local.set_shields(false).await?;
        Ok(closed)
    }

    /// The serve config and its `Etag`, once it closes every port of the node
    /// ([`closed_ports`]), but for 443 when the node serves `https` there
    /// itself, and otherwise as it was. With a port open the node first
    /// refuses every connection, its services' too, so a failure leaves none
    /// of them leading to the host's loopback; lowering the shields again is
    /// the caller's. Hold `writes`.
    async fn close_ports(&self, https: bool) -> anyhow::Result<(Option<String>, Value)> {
        let closed = closed_ports(https);
        let (mut etag, mut config) = self.local.serve_config().await?;
        if config.get("TCP") == Some(&closed) {
            return Ok((etag, config));
        }
        self.local.set_shields(true).await?;
        // tailscaled refuses to change what a port serves in one write, so
        // whatever else a port serves goes first, with what it leads to.
        if let Some(ports) = config.get_mut("TCP").and_then(Value::as_object_mut) {
            let before = ports.len();
            ports.retain(|port, handler| closed.get(port) == Some(handler));
            if ports.len() != before {
                if let Some(config) = config.as_object_mut() {
                    config.remove("Web");
                }
                self.local
                    .set_serve_config(&config, etag.as_deref())
                    .await?;
                etag = self.local.serve_config().await?.0;
            }
        }
        config["TCP"] = closed;
        self.local
            .set_serve_config(&config, etag.as_deref())
            .await?;
        self.local.serve_config().await
    }

    /// Serves `config`, which proxies to `ports` by label, unless the node
    /// already does: it serves `current`, read as `etag`. Hold `writes`.
    async fn serve(
        &self,
        (etag, current): (Option<String>, Value),
        config: Value,
        ports: BTreeMap<String, u16>,
    ) -> anyhow::Result<()> {
        if current != config {
            // Should the answer get lost, it may still have taken effect.
            let written = (ports.iter()).map(|(label, port)| (*port, Some(label.clone())));
            self.served
                .send_modify(|served| served.doubtful.extend(written));
            self.local
                .set_serve_config(&config, etag.as_deref())
                .await?;
        }
        self.served.send_replace(Served {
            known: true,
            ports,
            ..Served::default()
        });
        Ok(())
    }

    /// Waits, up to `timeout`, until Serve proxies nothing to an
    /// Instance's `public` port or any of its `addresses`, each the port of
    /// the Worker it names, as once a pass takes up the new Instance's
    /// ports for everything the node serves of the App; returns whether it did. A
    /// port is one Instance's while that Instance runs, so no other App
    /// can hold it. After a timeout they count as `proxied` until a
    /// pass has settled them.
    async fn unserved(&self, public: u16, addresses: &[(String, u16)], timeout: Duration) -> bool {
        let ports: Vec<u16> = (addresses.iter())
            .map(|(_, port)| *port)
            .chain([public])
            .collect();
        let mut served = self.served.subscribe();
        // Before the first pass nothing is known. Only an Instance with a
        // public port alone goes without waiting: its App keeps that block.
        let public_only = addresses.is_empty();
        let unserved = tokio::time::timeout(timeout, async {
            // A pass may already have read the old target but not yet
            // recorded its Serve write. It holds `writes` through both.
            drop(self.writes.lock().await);
            served
                .wait_for(|served| (served.known || public_only) && !served.any(&ports))
                .await
                .map(|_| ())
        })
        .await
        .is_ok_and(|waited| waited.is_ok());
        if !unserved {
            let labelled = (addresses.iter()).map(|(label, port)| (*port, Some(label.clone())));
            self.served
                .send_modify(|served| served.doubtful.extend(labelled.chain([(public, None)])));
        }
        unserved
    }

    /// Whether Serve proxies another address than `label`'s to `port`, or may.
    fn leads_another(&self, label: &str, port: u16) -> bool {
        (self.served.borrow().leads()).any(|(led, by)| led == port && by != Some(label))
    }

    /// Every port Serve proxies to, or may.
    fn proxied(&self) -> BTreeSet<u16> {
        self.served.borrow().all().collect()
    }

    /// Records the latest error for status, waking its subscribers.
    fn record_error(&self, error: Option<String>) {
        let previous =
            std::mem::replace(&mut self.diagnostics.lock().unwrap().error, error.clone());
        if previous != error {
            self.notify();
        }
    }

    fn notify(&self) {
        if let Some(changed) = self.changed.get() {
            changed.notify_one();
        }
    }

    /// Records a failure to `what` from `cause` for status, logs it as
    /// `repeats` decides, and returns how long to wait before retrying.
    fn retry(
        &self,
        backoff: &mut Backoff,
        repeats: &mut Repeats,
        what: &str,
        cause: &str,
    ) -> Duration {
        let delay = backoff.delay(Duration::ZERO);
        let message = format!("{what}: {cause}");
        if repeats.report(cause) {
            eprintln!(
                "organismd: {}{message}; retrying in {}s (failure {})",
                self.who,
                delay.as_secs_f64(),
                repeats.count
            );
        }
        self.record_error(Some(message));
        delay
    }

    /// Spawns `tailscaled`, joins it and lets `keeper` keep it serving, and
    /// starts it again with backoff whenever it exits on its own.
    async fn supervise(&self, keeper: &impl Keeper) {
        let mut backoff = Backoff::default();
        loop {
            let started = Instant::now();
            let exit = match self.spawn() {
                Ok(child) => match self.run(child, keeper).await {
                    Some(exit) => exit,
                    None => return,
                },
                Err(error) => format!("{error:#}"),
            };
            let delay = backoff.delay(started.elapsed());
            eprintln!(
                "organismd: {}{exit}; starting it again in {}s",
                self.who,
                delay.as_secs_f64()
            );
            {
                let mut diagnostics = self.diagnostics.lock().unwrap();
                diagnostics.pid = None;
                diagnostics.restarts += 1;
                diagnostics.error = Some(exit);
            }
            self.notify();
            tokio::select! {
                () = tokio::time::sleep(delay) => {}
                () = self.stop.cancelled() => return,
                () = self.kill.cancelled() => return,
            }
        }
    }

    /// Runs one `tailscaled` until it exits on its own or can't be prepared,
    /// returning what happened, or until it is stopped or killed, returning
    /// `None`. While it runs, and isn't leaving, the node is kept on the tailnet
    /// serving what `keeper` keeps.
    async fn run(&self, mut child: Child, keeper: &impl Keeper) -> Option<String> {
        let pid = child.id();
        self.diagnostics.lock().unwrap().pid = pid;
        let maintaining = async {
            tokio::select! {
                biased;
                () = self.leaving.cancelled() => std::future::pending().await,
                unprepared = self.maintain(keeper) => unprepared,
            }
        };
        tokio::pin!(maintaining);
        tokio::select! {
            status = child.wait() => {
                let status = status.unwrap_or_else(|error| {
                    eprintln!("organismd: {}wait for tailscaled: {error}", self.who);
                    ExitStatus::default()
                });
                Some(format!("tailscaled exited ({status})"))
            }
            unprepared = &mut maintaining => {
                terminate(&mut child, &self.kill).await;
                Some(format!("stopped tailscaled: {unprepared}"))
            }
            () = self.kill.cancelled() => {
                let _ = child.kill().await;
                self.diagnostics.lock().unwrap().pid = None;
                None
            }
            () = self.stop.cancelled() => {
                terminate(&mut child, &self.kill).await;
                self.diagnostics.lock().unwrap().pid = None;
                println!("organismd: {}tailscaled stopped", self.who);
                None
            }
        }
    }

    /// Joins the tailnet, then has `keeper` keep what the node serves in
    /// place, and joins again should the node ever need a login once more.
    /// Returns only when `tailscaled` must start again, with the reason.
    async fn maintain(&self, keeper: &impl Keeper) -> String {
        loop {
            if let Err(cause) = self.join_tailnet(keeper).await {
                return cause;
            }
            if let Err(error) = keeper.keep().await {
                return format!("{error:#}");
            }
            eprintln!(
                "organismd: {}the node left the tailnet; joining it again",
                self.who
            );
        }
    }

    fn spawn(&self) -> anyhow::Result<Child> {
        machine::create_state_dir(&self.state_dir)?;
        if let Err(error) = self.account.share(&self.state_dir) {
            eprintln!(
                "organismd: {}tailscaled starts without the shared Let's Encrypt account and may register its own: {error:#}",
                self.who
            );
        }
        // It may come back under others.
        self.tell_addresses(Vec::new());
        // Again before every start: tailscaled would make a directory lost
        // since then itself, open to everyone.
        if let Some(dir) = self.local.socket.parent() {
            ensure_socket_dir(dir)?;
        }
        check_socket_length(&self.local.socket)?;
        check_socket_owner(&self.local.socket, false)?;
        let mut command = Command::new("tailscaled");
        // None of organismd's credentials reach tailscaled. HOME is its own
        // state directory, so nothing it writes lands outside the data
        // directory.
        command
            .env_clear()
            .envs(inherited_env().filter(|(key, _)| *key != "HOME"))
            .env("HOME", &self.state_dir)
            .arg("--tun=userspace-networking")
            .arg(format!("--statedir={}", self.state_dir.display()))
            .arg(format!("--socket={}", self.local.socket.display()))
            .arg(format!("--port={}", self.join.port))
            .arg("--no-logs-no-support")
            .args(self.join.portable.then_some(PORTABLE).into_iter().flatten())
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true);
        // One that outlived organismd would hold its socket against the next
        // one's.
        supervise(&mut command, None);
        let mut child = command.spawn().context("start tailscaled")?;
        let stdout = child.stdout.take().expect("stdout is piped");
        let stderr = child.stderr.take().expect("stderr is piped");
        tokio::spawn(pass_through(stdout, self.prefix.clone(), false, |_| {}));
        tokio::spawn(pass_through(stderr, self.prefix.clone(), true, |_| {}));
        Ok(child)
    }

    /// Brings the node onto the tailnet, retrying with backoff until it is
    /// `Running`. A node with persisted state needs no key; one that needs a
    /// login gets a freshly minted one. A failure marked [`Restart`] is the
    /// error, at once.
    async fn join_tailnet(&self, keeper: &impl Keeper) -> Result<(), String> {
        let mut backoff = Backoff::default();
        let mut repeats = Repeats::default();
        loop {
            match self.try_join(keeper).await {
                Ok(()) => {
                    self.record_error(None);
                    return Ok(());
                }
                Err(error) => {
                    let cause = format!("{error:#}");
                    if error.is::<Restart>() {
                        return Err(cause);
                    }
                    keeper.off_tailnet(&format!("join the tailnet: {cause}"));
                    let delay = self.retry(&mut backoff, &mut repeats, "join the tailnet", &cause);
                    tokio::time::sleep(delay).await;
                }
            }
        }
    }

    async fn try_join(&self, keeper: &impl Keeper) -> anyhow::Result<()> {
        self.status_once(|_| true).await?;
        keeper.prepare().await.context(Restart::Unprepared)?;
        if self.settled_status().await?.backend_state == "NeedsLogin" {
            keeper.free_name().await?;
        }
        {
            let _joining = self.joining.lock().await;
            self.bring_up(keeper, &self.join.tags(), None).await?;
        }
        keeper.joined().await
    }

    /// Brings the node onto the tailnet, with `tags` and `key`, else a fresh
    /// one, if it isn't yet. Hold `joining`.
    async fn bring_up(
        &self,
        keeper: &impl Keeper,
        tags: &[String],
        key: Option<Secret>,
    ) -> anyhow::Result<()> {
        let status = self.settled_status().await?;
        match status.backend_state.as_str() {
            "Running" => return self.keep_device(),
            "Starting" => {}
            "NeedsLogin" => {
                // It would join beside its old device, which has the name.
                if self.state_dir.join(LOGOUT_FILE).try_exists()? {
                    self.log_out(keeper).await?;
                }
                let key = match key {
                    Some(key) => key,
                    None => self.mint(tags).await?,
                };
                self.log_in(tags, key).await?;
                println!(
                    "organismd: {}joining the tailnet as {} with a single-use auth key",
                    self.who, self.join.hostname
                );
            }
            "Stopped" => {
                // With other tags than it had this leaves it NeedsLogin, still
                // as its old device.
                let marker = self.state_dir.join(LOGOUT_FILE);
                if self.join.ephemeral && !marker.try_exists()? {
                    write_atomic(&self.state_dir.join(LOGOUT_FILE), b"")?;
                }
                self.local
                    .post(
                        "/localapi/v0/start",
                        json!({ "UpdatePrefs": self.prefs(tags)? }),
                    )
                    .await?;
            }
            other => bail!("tailscaled is {other}"),
        }
        let status = self.running(|_| true).await?;
        self.keep_device()?;
        let name = status
            .self_node
            .map(|node| node.dns_name.trim_end_matches('.').to_string())
            .unwrap_or_default();
        println!("organismd: {}on the tailnet as {name}", self.who);
        Ok(())
    }

    /// The prefs the node joins with. It joins refusing every connection,
    /// until its `Keeper` has closed its ports. These replace every pref, so
    /// `prepare`'s alone wouldn't last. Refuses tags that are organismd's own,
    /// which a Registry record may hold from before the config named them.
    fn prefs(&self, tags: &[String]) -> anyhow::Result<Value> {
        if let Some(tag) = self.join.refused(tags) {
            bail!("{tag} is organismd's own tag; deploy the App with other tags");
        }
        Ok(json!({
            "WantRunning": true,
            "Hostname": self.join.hostname,
            "AdvertiseTags": tags,
            "ShieldsUp": true,
        }))
    }

    /// A fresh key to log in with that carries `tags`. None once the node is
    /// stopping: a login cut short could leave a device that `tailscaled` has
    /// no key for.
    async fn mint(&self, tags: &[String]) -> anyhow::Result<Secret> {
        // Before a key is minted for tags it may not have.
        self.prefs(tags)?;
        let key = self.api.mint_key(&self.join, tags).await?;
        if self.draining.load(Ordering::SeqCst) {
            bail!("organismd is stopping the node");
        }
        Ok(key)
    }

    /// Logs the node in with `key`, which carries `tags`.
    async fn log_in(&self, tags: &[String], key: Secret) -> anyhow::Result<()> {
        let prefs = self.prefs(tags)?;
        // A logout since the key was minted may have taken a while.
        if self.draining.load(Ordering::SeqCst) {
            bail!("organismd is stopping the node");
        }
        // `start` alone leaves a node with no key in NeedsLogin;
        // `login-interactive` logs in with the key, as `tailscale up`
        // does. Each login makes another device, so a node that has one logs
        // out first.
        self.local
            .post(
                "/localapi/v0/start",
                json!({ "AuthKey": key.0, "UpdatePrefs": prefs }),
            )
            .await?;
        self.local
            .post("/localapi/v0/login-interactive", json!({}))
            .await?;
        Ok(())
    }

    /// Logs the node out, which removes its device from the tailnet and frees
    /// its name at once when it is ephemeral. That drops its serve config and
    /// prefs too. Until one succeeds the node never logs in. Hold `joining`.
    async fn log_out(&self, keeper: &impl Keeper) -> anyhow::Result<()> {
        write_atomic(&self.state_dir.join(LOGOUT_FILE), LOGOUT_DUE)?;
        let logout = async {
            // Without a key this does nothing.
            (self.local.post("/localapi/v0/logout", json!({})).await)
                .context(Restart::LoggingOut)?;
            self.status_once(|status| status.backend_state == "NeedsLogin")
                .await?;
            anyhow::Ok(())
        };
        keeper.giving_up(logout).await?;
        self.forget_logout()
    }

    /// Whether the node was to give its device up, and has yet to log out of
    /// it, which it does even when it is still on the tailnet as it.
    fn logout_due(&self) -> bool {
        std::fs::read(self.state_dir.join(LOGOUT_FILE)).is_ok_and(|marker| marker == LOGOUT_DUE)
    }

    /// The node is on the tailnet, as the device it goes on as unless a logout
    /// is due.
    fn keep_device(&self) -> anyhow::Result<()> {
        match self.logout_due() {
            true => Ok(()),
            false => self.forget_logout(),
        }
    }

    /// The node has no old device any more, or goes on as it.
    fn forget_logout(&self) -> anyhow::Result<()> {
        let path = self.state_dir.join(LOGOUT_FILE);
        match std::fs::remove_file(&path) {
            Err(error) if error.kind() != std::io::ErrorKind::NotFound => {
                Err(error).with_context(|| format!("remove {}", path.display()))
            }
            _ => Ok(()),
        }
    }

    /// Has the node, which has joined, take on the tags it should have: it
    /// logs out and joins again as another device of the same name. Logging in
    /// over the old device would leave that one on the tailnet with the name.
    /// It must serve nothing with its shields up, and ends up so.
    async fn retag(&self, keeper: &impl Keeper) -> anyhow::Result<()> {
        let _joining = self.joining.lock().await;
        let tags = self.join.tags();
        let retagged = async {
            // First, since the policy may let nobody mint one for these tags:
            // the node then stays joined as it is, and the App's own calls go
            // on.
            let key = self.mint(&tags).await?;
            println!(
                "organismd: {}logging {} out to join again with the tags {}",
                self.who,
                self.join.hostname,
                tags.join(", ")
            );
            self.log_out(keeper).await?;
            self.bring_up(keeper, &tags, Some(key)).await?;
            self.running(|status| status.has_tags(&tags)).await
        };
        (retagged.await).with_context(|| format!("take on the tags {}", tags.join(", ")))?;
        Ok(())
    }

    /// The node's status once it is on the tailnet and `holds` is true of it.
    async fn running(&self, holds: impl Fn(&LocalStatus) -> bool) -> anyhow::Result<LocalStatus> {
        let deadline = Instant::now() + RUNNING_TIMEOUT;
        loop {
            let status = self.status().await?;
            let running = status.backend_state == "Running";
            if running && holds(&status) {
                return Ok(status);
            }
            if Instant::now() >= deadline {
                if running {
                    bail!(
                        "the tailnet still gives the node the tags {:?} after {}s",
                        status.tags(),
                        RUNNING_TIMEOUT.as_secs()
                    );
                }
                bail!(
                    "the node is still {} after {}s",
                    status.backend_state,
                    RUNNING_TIMEOUT.as_secs()
                );
            }
            tokio::time::sleep(Duration::from_millis(250)).await;
        }
    }

    /// The node's status once `tailscaled` serves its LocalAPI and has
    /// loaded its state.
    async fn settled_status(&self) -> anyhow::Result<LocalStatus> {
        self.status_once(|status| status.backend_state != "NoState")
            .await
    }

    /// The node's status once `tailscaled` serves its LocalAPI and `holds` is
    /// true of it.
    async fn status_once(
        &self,
        holds: impl Fn(&LocalStatus) -> bool,
    ) -> anyhow::Result<LocalStatus> {
        let deadline = Instant::now() + SOCKET_TIMEOUT;
        loop {
            let status = self.status().await;
            match status {
                Ok(status) if holds(&status) => return Ok(status),
                Ok(_) | Err(_) if Instant::now() < deadline => {
                    tokio::time::sleep(Duration::from_millis(25)).await;
                }
                Ok(status) => bail!("tailscaled is still {}", status.backend_state),
                Err(error) => {
                    return Err(error.context(format!(
                        "tailscaled served no LocalAPI within {}s",
                        SOCKET_TIMEOUT.as_secs()
                    )));
                }
            }
        }
    }
}

/// The service name of the App or Worker Service `label`, or of the API
/// Service `label`.
fn service_name(label: &str) -> String {
    format!("svc:{label}")
}

/// What a service's `comment` says when organismd defined it for `app` of
/// the Organism `organism_id`.
fn ownership_marker(organism_id: &str, app: &str) -> String {
    format!("{}{app}", app_marker_prefix(organism_id))
}

/// How the `comment` of every service organismd defined for an App of the
/// Organism `organism_id` starts, a Worker Service's included.
fn app_marker_prefix(organism_id: &str) -> String {
    format!("organismd: Organism {organism_id}, App ")
}

/// What a service's `comment` says when organismd defined it as the Worker
/// Service `label` of `app` of the Organism `organism_id`.
fn worker_service_marker(organism_id: &str, app: &str, label: &str) -> String {
    let app = ownership_marker(organism_id, app);
    format!("{app}, Worker Service {label}")
}

/// What a service's `comment` says when organismd defined it as the API
/// Service of the Organism `organism_id`.
fn api_ownership_marker(organism_id: &str) -> String {
    format!("organismd: Organism {organism_id}, API")
}

/// The serve config's `TCP` that answers every TCP port of the node's own
/// addresses with an HTTP handler that serves nothing (404). In userspace
/// networking `tailscaled` passes a permitted connection to a port it doesn't
/// serve on to the same port of the host's loopback, where a peer could skip
/// Serve and forge the identity headers an App trusts; no setting turns that
/// off. UDP has no such handler, so it is still passed on. With `https`, port
/// 443 is the node's own HTTPS instead.
fn closed_ports(https: bool) -> Value {
    let ports: serde_json::Map<String, Value> = (1..=u16::MAX)
        .map(|port| match port {
            443 if https => (port.to_string(), json!({ "HTTPS": true })),
            _ => (port.to_string(), json!({ "HTTP": true })),
        })
        .collect();
    Value::Object(ports)
}

/// The serve config that serves each service over HTTPS on 443, proxying to
/// its address in `proxies`, and nothing else, with the node's own ports
/// closed.
fn serve_config(proxies: &BTreeMap<String, ProxyTarget>, suffix: &str) -> Value {
    if proxies.is_empty() {
        return json!({ "TCP": closed_ports(false) });
    }
    let services: serde_json::Map<String, Value> = proxies
        .iter()
        .map(|(label, proxy)| (service_name(label), https_config(label, suffix, proxy)))
        .collect();
    json!({ "TCP": closed_ports(false), "Services": services })
}

/// The serve config of a machine that serves `label` over HTTPS on 443,
/// proxying to `proxy`, with its other ports closed.
fn machine_config(label: &str, suffix: &str, proxy: &ProxyTarget) -> Value {
    let mut config = https_config(label, suffix, proxy);
    config["TCP"] = closed_ports(true);
    config
}

/// What a service or a machine serves to proxy HTTPS on 443 for `label` to
/// `proxy`.
fn https_config(label: &str, suffix: &str, proxy: &ProxyTarget) -> Value {
    let mut handler = json!({ "Proxy": format!("http://{}", reachable(proxy.address)) });
    if proxy.accept_access_cap {
        handler["AcceptAppCaps"] = json!([WORKER_ACCESS_CAP]);
    }
    let web = json!({ format!("{label}.{suffix}:443"): { "Handlers": { "/": handler } } });
    json!({ "TCP": { "443": { "HTTPS": true } }, "Web": web })
}

/// The port `serves`, what a service or a machine serves, proxies to.
fn proxied_port(serves: &Value) -> Option<u16> {
    let web = serves["Web"].as_object()?.values().next()?;
    let proxy = web["Handlers"]["/"]["Proxy"].as_str()?;
    proxy.rsplit_once(':')?.1.parse().ok()
}

/// The port `config`, a serve config, proxies each service to, by label.
fn proxied_ports(config: &Value) -> BTreeMap<String, u16> {
    (config["Services"].as_object().into_iter().flatten())
        .filter_map(|(name, service)| {
            let label = name.strip_prefix("svc:")?;
            Some((label.to_string(), proxied_port(service)?))
        })
        .collect()
}

/// `address` with an unspecified IP replaced by loopback, so `tailscaled`
/// can connect to it.
fn reachable(address: SocketAddr) -> SocketAddr {
    let ip = match address.ip() {
        IpAddr::V4(ip) if ip.is_unspecified() => IpAddr::V4(Ipv4Addr::LOCALHOST),
        IpAddr::V6(ip) if ip.is_unspecified() => IpAddr::V6(Ipv6Addr::LOCALHOST),
        ip => ip,
    };
    SocketAddr::new(ip, address.port())
}

/// SIGTERM, then SIGKILL if `tailscaled` outlives [`STOP_GRACE`] or `kill`
/// fires first, as it does when the lease is lost mid-stop.
async fn terminate(child: &mut Child, kill: &CancellationToken) {
    if let Some(pid) = child.id() {
        // SAFETY: kill has no memory-safety preconditions, and the child
        // isn't reaped yet, so its pid is still its own.
        unsafe {
            libc::kill(pid as libc::pid_t, libc::SIGTERM);
        }
    }
    tokio::select! {
        exited = tokio::time::timeout(STOP_GRACE, child.wait()) => {
            if exited.is_err() {
                let _ = child.kill().await;
            }
        }
        () = kill.cancelled() => {
            let _ = child.kill().await;
        }
    }
}

/// Refuses a socket path another user holds, since organismd hands
/// `tailscaled` auth keys.
/// With `required`, the socket must also exist.
fn check_socket_owner(path: &Path, required: bool) -> anyhow::Result<()> {
    let metadata = match std::fs::symlink_metadata(path) {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound && !required => {
            return Ok(());
        }
        Err(error) => {
            return Err(error).with_context(|| format!("inspect {}", path.display()));
        }
    };
    check_owned_by_us(
        &metadata,
        &format!("the tailscaled socket {}", path.display()),
    )?;
    if !metadata.file_type().is_socket() {
        bail!(
            "refusing the tailscaled socket {}: it is not a socket",
            path.display()
        );
    }
    Ok(())
}

/// `tailscaled`'s LocalAPI on its private socket.
struct LocalApi {
    socket: PathBuf,
}

/// The parts of LocalAPI `GET /localapi/v0/status` organismd reads.
#[derive(Deserialize)]
#[serde(rename_all = "PascalCase")]
struct LocalStatus {
    backend_state: String,
    #[serde(rename = "Self", default)]
    self_node: Option<SelfNode>,
    #[serde(rename = "MagicDNSSuffix", default)]
    magic_dns_suffix: String,
}

impl LocalStatus {
    /// The tags the tailnet gives the node.
    fn tags(&self) -> &[String] {
        (self.self_node.as_ref())
            .and_then(|node| node.tags.as_deref())
            .unwrap_or_default()
    }

    /// Whether the node has exactly `tags`, in any order.
    fn has_tags(&self, tags: &[String]) -> bool {
        same_tags(self.tags(), tags)
    }
}

/// Whether `a` and `b` are the same tags, in any order. Tailscale ignores
/// their case.
pub fn same_tags(a: &[String], b: &[String]) -> bool {
    let set = |tags: &[String]| -> BTreeSet<String> {
        tags.iter().map(|tag| tag.to_ascii_lowercase()).collect()
    };
    set(a) == set(b)
}

#[derive(Deserialize)]
#[serde(rename_all = "PascalCase")]
struct SelfNode {
    #[serde(rename = "DNSName", default)]
    dns_name: String,
    #[serde(rename = "TailscaleIPs", default)]
    addresses: Option<Vec<IpAddr>>,
    #[serde(default)]
    tags: Option<Vec<String>>,
    /// The node's capabilities; `service-host` lists, in each of its
    /// values, every service the node is approved to host with its VIPs.
    #[serde(default)]
    cap_map: Option<BTreeMap<String, Option<Vec<Value>>>>,
}

impl LocalStatus {
    /// The services the node is approved to host, read from its
    /// `Self.CapMap["service-host"]` (the Tailscale API can't say).
    fn approved_services(&self) -> BTreeSet<String> {
        let values = (self.self_node.as_ref())
            .and_then(|node| node.cap_map.as_ref())
            .and_then(|caps| caps.get(SERVICE_HOST_CAP))
            .and_then(Option::as_ref);
        values
            .into_iter()
            .flatten()
            .filter_map(Value::as_object)
            .flat_map(|services| services.keys().cloned())
            .collect()
    }
}

/// The parts of LocalAPI `GET /localapi/v0/prefs` organismd reads.
#[derive(Deserialize)]
#[serde(rename_all = "PascalCase")]
struct LocalPrefs {
    #[serde(default)]
    advertise_services: Option<Vec<String>>,
    /// Whether the node refuses every connection from the tailnet.
    #[serde(default)]
    shields_up: bool,
}

impl LocalApi {
    async fn status(&self) -> anyhow::Result<LocalStatus> {
        let (_, body) = self
            .request(Method::GET, "/localapi/v0/status", &[], None)
            .await?;
        serde_json::from_slice(&body).context("decode tailscaled's status")
    }

    async fn post(&self, path: &str, body: Value) -> anyhow::Result<Bytes> {
        let (_, body) = self.request(Method::POST, path, &[], Some(&body)).await?;
        Ok(body)
    }

    async fn prefs(&self) -> anyhow::Result<LocalPrefs> {
        let (_, body) = self
            .request(Method::GET, "/localapi/v0/prefs", &[], None)
            .await?;
        serde_json::from_slice(&body).context("decode tailscaled's prefs")
    }

    /// Refuses every connection from the tailnet, or leaves them to the
    /// policy again. Neither touches connections the node makes, nor those
    /// already open. `tailscaled` keeps the setting in its state.
    async fn set_shields(&self, up: bool) -> anyhow::Result<()> {
        if self.prefs().await?.shields_up != up {
            let body = json!({ "ShieldsUp": up, "ShieldsUpSet": true });
            self.request(Method::PATCH, "/localapi/v0/prefs", &[], Some(&body))
                .await?;
        }
        Ok(())
    }

    /// The services the node advertises.
    async fn advertised(&self) -> anyhow::Result<BTreeSet<String>> {
        Ok((self.prefs().await?)
            .advertise_services
            .unwrap_or_default()
            .into_iter()
            .collect())
    }

    /// Advertises exactly `services`.
    async fn advertise(&self, services: &BTreeSet<String>) -> anyhow::Result<()> {
        let body = json!({ "AdvertiseServices": services, "AdvertiseServicesSet": true });
        self.request(Method::PATCH, "/localapi/v0/prefs", &[], Some(&body))
            .await?;
        Ok(())
    }

    /// The serve config and its `Etag`.
    async fn serve_config(&self) -> anyhow::Result<(Option<String>, Value)> {
        let (headers, body) = self
            .request(Method::GET, "/localapi/v0/serve-config", &[], None)
            .await?;
        let etag = headers
            .get(hyper::header::ETAG)
            .and_then(|value| value.to_str().ok())
            .map(str::to_string);
        let config: Value =
            serde_json::from_slice(&body).context("decode tailscaled's serve config")?;
        // An empty config may read as null.
        Ok((etag, if config.is_null() { json!({}) } else { config }))
    }

    /// Replaces the serve config, unless it changed since it read as `etag`.
    async fn set_serve_config(&self, config: &Value, etag: Option<&str>) -> anyhow::Result<()> {
        let headers: Vec<(HeaderName, String)> = etag
            .map(|etag| (hyper::header::IF_MATCH, etag.to_string()))
            .into_iter()
            .collect();
        self.request(
            Method::POST,
            "/localapi/v0/serve-config",
            &headers,
            Some(config),
        )
        .await?;
        Ok(())
    }

    async fn request(
        &self,
        method: Method,
        path: &str,
        headers: &[(HeaderName, String)],
        body: Option<&Value>,
    ) -> anyhow::Result<(HeaderMap, Bytes)> {
        check_socket_owner(&self.socket, true)?;
        let body = body.map(|body| Bytes::from(body.to_string()));
        let stream = UnixStream::connect(&self.socket)
            .await
            .with_context(|| format!("connect to tailscaled at {}", self.socket.display()))?;
        let (status, headers, body) = tokio::time::timeout(
            LOCALAPI_TIMEOUT,
            crate::http::request_with(stream, method, LOCALAPI_HOST, path, headers, body),
        )
        .await
        .with_context(|| format!("tailscaled didn't answer {path} in time"))??;
        if !status.is_success() {
            bail!(
                "tailscaled answered {status} to {path}: {}",
                String::from_utf8_lossy(&body).trim()
            );
        }
        Ok((headers, body))
    }
}

/// The Tailscale REST API, reached with the OAuth client secret.
struct Api {
    http: reqwest::Client,
    base: String,
    secret: Secret,
    /// The latest access token and when organismd stops using it.
    token: Mutex<Option<(Secret, Instant)>>,
}

#[derive(Deserialize)]
struct Token {
    access_token: String,
    #[serde(default)]
    expires_in: Option<u64>,
}

/// The parts of a Tailscale Service definition organismd reads.
#[derive(Deserialize)]
struct Service {
    #[serde(default)]
    comment: String,
    /// The service's VIPs, kept by every redefinition.
    #[serde(default)]
    addrs: Option<Value>,
}

/// What deleting a service's definition found.
enum Removal {
    Deleted,
    Absent,
    /// A service of the name that organismd didn't define, left alone.
    NotOurs,
}

/// What [`Api::ensure`] found of an App's service.
enum Definition {
    /// organismd just defined it.
    Defined,
    /// organismd's definition was already there.
    Present,
    /// Someone else's service holds the name; why, for status.
    Conflict(String),
}

#[derive(Deserialize)]
struct Key {
    key: String,
}

impl Api {
    /// An access token for the OAuth client, reused until shortly before it
    /// expires.
    async fn token(&self) -> anyhow::Result<Secret> {
        if let Some((token, until)) = &*self.token.lock().unwrap()
            && Instant::now() < *until
        {
            return Ok(token.clone());
        }
        // The client secret alone identifies the client; no client id.
        let form = format!(
            "client_secret={}",
            percent_encoding::utf8_percent_encode(
                &self.secret.0,
                percent_encoding::NON_ALPHANUMERIC
            )
        );
        let token: Token = self
            .send(
                "exchange the OAuth client secret for a token",
                self.http
                    .post(format!("{}/api/v2/oauth/token", self.base))
                    .header("Content-Type", "application/x-www-form-urlencoded")
                    .body(form),
            )
            .await?;
        let lifetime = Duration::from_secs(token.expires_in.unwrap_or(3600));
        let until = Instant::now() + lifetime.saturating_sub(TOKEN_MARGIN);
        let token = Secret(token.access_token);
        *self.token.lock().unwrap() = Some((token.clone(), until));
        Ok(token)
    }

    /// A single-use, pre-authorized auth key to `join` with, carrying `tags`.
    async fn mint_key(&self, join: &Join, tags: &[String]) -> anyhow::Result<Secret> {
        let token = self.token().await?;
        let body = json!({
            "capabilities": {
                "devices": {
                    "create": {
                        "reusable": false,
                        "ephemeral": join.ephemeral,
                        "preauthorized": true,
                        "tags": tags,
                    }
                }
            },
            "expirySeconds": KEY_EXPIRY_SECONDS,
            "description": format!("organismd {}", join.hostname),
        });
        let key: Key = self
            .send(
                "mint an auth key",
                self.http
                    .post(format!("{}/api/v2/tailnet/-/keys", self.base))
                    .bearer_auth(&token.0)
                    .header("Content-Type", "application/json")
                    .body(body.to_string()),
            )
            .await?;
        Ok(Secret(key.key))
    }

    /// Makes sure the service `label` is defined with `tags` and the
    /// ownership marker `marker`: defines it when it is missing, or when
    /// `redefine`, and otherwise only checks it is there. A service of that
    /// name that organismd didn't define is left alone, as a conflict.
    async fn ensure(
        &self,
        label: &str,
        marker: &str,
        tags: &[String],
        redefine: bool,
    ) -> anyhow::Result<Definition> {
        let name = service_name(label);
        let token = self.token().await?;
        let url = self.service_url(&name);
        let existing = self.service(&name, &url, &token).await?;
        if let Some(existing) = &existing {
            if existing.comment != *marker {
                // Also what a changed bucket address looks like, since the
                // Organism's id derives from it.
                return Ok(Definition::Conflict(format!(
                    "Tailscale Service {name} exists and organismd didn't define it (its comment is {:?}, not {marker:?}); leaving it alone",
                    existing.comment
                )));
            }
            if !redefine {
                return Ok(Definition::Present);
            }
        }
        let mut definition = json!({
            "name": name,
            "comment": marker,
            "ports": ["tcp:443"],
            "tags": tags,
        });
        // A redefinition keeps the service's address.
        if let Some(addrs) = existing.and_then(|existing| existing.addrs) {
            definition["addrs"] = addrs;
        }
        let _: Value = self
            .send(
                &format!("define Tailscale Service {name}"),
                self.http
                    .put(&url)
                    .bearer_auth(&token.0)
                    .header("Content-Type", "application/json")
                    .body(definition.to_string()),
            )
            .await?;
        Ok(Definition::Defined)
    }

    /// Deletes the definition of the service `label`, unless organismd
    /// didn't define it with the ownership marker `marker`.
    async fn delete(&self, label: &str, marker: &str) -> anyhow::Result<Removal> {
        let name = service_name(label);
        let token = self.token().await?;
        let url = self.service_url(&name);
        let Some(existing) = self.service(&name, &url, &token).await? else {
            return Ok(Removal::Absent);
        };
        if existing.comment != marker {
            return Ok(Removal::NotOurs);
        }
        let what = format!("delete Tailscale Service {name}");
        let (status, body) = self
            .exchange(&what, self.http.delete(&url).bearer_auth(&token.0))
            .await?;
        match status {
            status if status.is_success() => Ok(Removal::Deleted),
            reqwest::StatusCode::NOT_FOUND => Ok(Removal::Absent),
            status => Err(refused(&what, status, &body)),
        }
    }

    /// The `comment` of the service `label`, or `None` when there is none.
    async fn marker(&self, label: &str) -> anyhow::Result<Option<String>> {
        let name = service_name(label);
        let token = self.token().await?;
        let existing = self
            .service(&name, &self.service_url(&name), &token)
            .await?;
        Ok(existing.map(|service| service.comment))
    }

    /// The URL of the service `name`'s definition.
    fn service_url(&self, name: &str) -> String {
        format!("{}/api/v2/tailnet/-/services/{name}", self.base)
    }

    /// The service `name` at `url`, or `None` when there is none.
    async fn service(
        &self,
        name: &str,
        url: &str,
        token: &Secret,
    ) -> anyhow::Result<Option<Service>> {
        let what = format!("read Tailscale Service {name}");
        let (status, body) = self
            .exchange(&what, self.http.get(url).bearer_auth(&token.0))
            .await?;
        // A machine has the name, as an App's own does.
        let machine = status == reqwest::StatusCode::BAD_REQUEST
            && String::from_utf8_lossy(&body).contains("not a service");
        if status == reqwest::StatusCode::NOT_FOUND || machine {
            return Ok(None);
        }
        if !status.is_success() {
            return Err(refused(&what, status, &body));
        }
        serde_json::from_slice(&body)
            .map(Some)
            .with_context(|| format!("{what}: decode the Tailscale API's answer"))
    }

    async fn send<T: for<'de> Deserialize<'de>>(
        &self,
        what: &str,
        request: reqwest::RequestBuilder,
    ) -> anyhow::Result<T> {
        let (status, body) = self.exchange(what, request).await?;
        if !status.is_success() {
            return Err(refused(what, status, &body));
        }
        serde_json::from_slice(&body)
            .with_context(|| format!("{what}: decode the Tailscale API's answer"))
    }

    async fn exchange(
        &self,
        what: &str,
        request: reqwest::RequestBuilder,
    ) -> anyhow::Result<(reqwest::StatusCode, Bytes)> {
        let response = request
            .send()
            .await
            .with_context(|| format!("{what}: reach the Tailscale API"))?;
        let status = response.status();
        let body = response
            .bytes()
            .await
            .with_context(|| format!("{what}: read the Tailscale API's answer"))?;
        // A revoked or otherwise refused token is fetched anew next time.
        if status == reqwest::StatusCode::UNAUTHORIZED {
            *self.token.lock().unwrap() = None;
        }
        Ok((status, body))
    }
}

/// The error for a request to `what` that the Tailscale API refused with
/// `status`.
fn refused(what: &str, status: reqwest::StatusCode, body: &[u8]) -> anyhow::Error {
    anyhow::anyhow!(
        "{what}: the Tailscale API answered {status}: {}",
        excerpt(body)
    )
}

/// The start of an answer's body, for an error message.
fn excerpt(body: &[u8]) -> String {
    String::from_utf8_lossy(body)
        .trim()
        .chars()
        .take(500)
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_release_and_unstable_versions() {
        assert_eq!(parse_version("1.102.4"), Some((1, 102, 4)));
        assert_eq!(parse_version("1.98.9-t1234abcd"), Some((1, 98, 9)));
        assert_eq!(parse_version("1.98"), None);
        assert_eq!(parse_version("v1.98.9"), None);
        assert!(parse_version("1.98.8").unwrap() < MIN_VERSION);
        assert!(parse_version("1.98.9").unwrap() >= MIN_VERSION);
        assert!(parse_version("1.102.0").unwrap() > MIN_VERSION);
    }

    #[test]
    fn reads_approval_from_the_service_host_capability() {
        let status: LocalStatus = serde_json::from_value(json!({
            "BackendState": "Running",
            "Self": { "CapMap": {
                "service-host": [
                    { "svc:shop": ["100.100.1.1", "fd7a::1"] },
                    { "svc:cart": ["100.100.1.2"] },
                ],
                "other": null,
            } },
        }))
        .unwrap();
        assert_eq!(
            status.approved_services(),
            BTreeSet::from(["svc:cart".to_string(), "svc:shop".to_string()])
        );
        let unapproved: LocalStatus = serde_json::from_value(json!({
            "BackendState": "Running",
            "Self": { "CapMap": { "service-host": null } },
        }))
        .unwrap();
        assert!(unapproved.approved_services().is_empty());
    }

    #[test]
    fn logs_a_repeated_cause_only_as_its_failures_double() {
        let mut repeats = Repeats::default();
        let logged: Vec<bool> = (0..8).map(|_| repeats.report("outage")).collect();
        assert_eq!(logged, [true, true, false, true, false, false, false, true]);
        assert!(repeats.report("another outage"));
    }

    #[test]
    fn hashes_the_data_dir_into_a_short_socket_path() {
        let a = socket_path(Path::new("/a/very/deep/data/dir")).unwrap();
        let b = socket_path(Path::new("/another/data/dir")).unwrap();
        assert_ne!(a, b);
        assert_eq!(a.file_name().unwrap(), "tailscaled.sock");
        let dir = a.parent().unwrap().file_name().unwrap().to_str().unwrap();
        assert!(dir.starts_with("organism-"), "{dir}");
        assert_eq!(dir.len(), "organism-".len() + 16);
    }

    #[test]
    fn a_machines_socket_path_is_as_long_for_any_app() {
        let data_dir = Path::new("/a/data/dir");
        let short = machine_socket_path(data_dir, "a");
        let longest = machine_socket_path(data_dir, &"a".repeat(63));
        assert_ne!(short, longest);
        assert_eq!(short.as_os_str().len(), longest.as_os_str().len());
        // Alone in its directory, which the App's Outbound filter is granted.
        let own = longest.strip_prefix(socket_dir(data_dir)).unwrap();
        assert_eq!(own.components().count(), 2);
        // Under a systemd user's runtime directory it fits with room to
        // spare; the App's name itself would not.
        let name = own.as_os_str().len();
        assert!("/run/user/4294967295/organism-0123456789abcdef/".len() + name < 107);
    }
}
