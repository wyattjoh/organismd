//! The celld runtime adapter: the only module that knows how to invoke celld.
//!
//! The Node lifecycle follows `celld dev`'s own supervisor
//! (`crates/celld/dev.rs` `start_node` and `stop_child`): a private process
//! group, a parent-death signal, a daemon-selected loopback operator port,
//! and a handoff-preserving shutdown before any signal.

use std::collections::BTreeSet;
use std::ffi::OsString;
use std::net::{Ipv4Addr, SocketAddr};
use std::os::unix::fs::MetadataExt as _;
use std::path::{Path, PathBuf};
use std::process::{ExitStatus, Stdio};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use anyhow::{Context, bail};
use bytes::Bytes;
use hyper::{Method, StatusCode};
use tokio::net::TcpStream;
use tokio::process::{Child, Command};
use tokio::sync::watch;

use crate::config::{Config, Credentials};
use crate::log::{self, AppLogs, Level, Parsed, Parser, log_line, pass_through};
use crate::sandbox::landlock::Ruleset;
use crate::storage::AppCredentials;

mod container_env;
mod hydration;
mod process_group;
mod store_diagnosis;

use hydration::Hydration;

pub use container_env::ContainerEnv;
pub use hydration::CellHydration;
pub use store_diagnosis::StoreDiagnosis;

/// celld's default bound on a draining Node (`CELLD_SHUTDOWN_TOTAL_MS`).
const DEFAULT_SHUTDOWN_TOTAL_MS: u64 = 40_000;
/// How much longer than celld's own bound organismd waits before SIGKILL.
const SHUTDOWN_MARGIN: Duration = Duration::from_secs(5);
const SHUTDOWN_REQUEST_TIMEOUT: Duration = Duration::from_secs(2);
const OUTPUT_DRAIN_TIMEOUT: Duration = Duration::from_secs(2);
const RELOAD_TIMEOUT: Duration = Duration::from_secs(30);
const HEALTH_TIMEOUT: Duration = Duration::from_secs(2);
const STATE_TIMEOUT: Duration = Duration::from_secs(2);
/// Bound waiting for celld to accept a connected operator socket so its
/// process can be verified before sending any privileged HTTP request.
const OPERATOR_ACCEPT_TIMEOUT: Duration = Duration::from_millis(500);
/// celld's public health endpoint, the only path it reserves.
const HEALTH_PATH: &str = "/.well-known/celld/health";

/// Settings organism controls. They are removed from the inherited
/// environment so the daemon's own environment can't override a Node's
/// storage, listener, or identity topology.
const CONTROLLED_ENV: &[&str] = &[
    "AWS_DEFAULT_REGION",
    "AWS_ENDPOINT",
    "AWS_ENDPOINT_URL",
    "AWS_REGION",
    "CELLD_ADDR",
    "CELLD_ADVERTISE",
    "CELLD_ASSET_CACHE_DIR",
    "CELLD_BUCKET",
    "CELLD_CLOUD",
    "CELLD_INTERNAL_ADDR",
    "CELLD_NODE",
    "CELLD_TEST_BUCKET",
    "CELLD_TRUST_FORWARDED_HEADERS",
    "CELLD_UNSAFE_PUBLIC_ADVERTISE",
    "CELLD_WATCH",
    "S3_ENDPOINT",
];

/// celld settings that past releases removed, each with the release that
/// removed it. celld refuses to start a Node whose environment names one,
/// even set to an empty value or its former default, so an App's `env` may
/// not name one either ([`removed_env`]). Read from the pinned celld 0.6.3's
/// `crates/celld/env_vars.rs` (`REMOVED`); its docs' "removed setting"
/// table lists most of them but names no release. Each was still read at
/// celld 0.4.1 and refused from 0.5.0 on, per the release tags' source.
/// Refresh it, and `REMOVED_ENV_PREFIXES`, on every celld bump.
const REMOVED_ENV: &[(&str, &str)] = &[
    ("CELLD_AI_BINDING", "0.5.0"),
    ("CELLD_AI_URL", "0.5.0"),
    ("CELLD_CLOUD_RESTART_ON_DEPLOY", "0.5.0"),
    ("CELLD_DRAIN_TOKEN_WAIT_MS", "0.5.0"),
    ("CELLD_EVICTIONS", "0.5.0"),
    ("CELLD_LOG_BUNDLE", "0.5.0"),
    ("CELLD_LOG_CAPTURE_WORKERS", "0.5.0"),
    ("CELLD_LOG_GROUP_COMMIT_MS", "0.5.0"),
    ("CELLD_MAX_LOADED_WORKERS", "0.5.0"),
    ("CELLD_OTEL_SINK", "0.5.0"),
    ("CELLD_OUTPUT_GATE", "0.5.0"),
    ("CELLD_PACED_HANDOFF", "0.5.0"),
    ("CELLD_PRESENCE_SHADOW", "0.5.0"),
    ("CELLD_QUEUE_PRODUCER_GROUP_MS", "0.5.0"),
    ("CELLD_REBALANCE_BATCH_CELLS", "0.5.0"),
    ("CELLD_SHUTDOWN_DRAIN_MS", "0.5.0"),
    ("CELLD_STORAGE_PROBE", "0.5.0"),
    ("CELLD_TEST_OTEL_SWEEP_MS", "0.5.0"),
    // celld ignores an empty value of this one alone, but an App naming it
    // means to use it, so it is refused whatever its value.
    ("CELLD_WORKER_LOADER", "0.5.0"),
    ("CELLD_VARS_FILE", "0.5.0"),
];

/// Removed families of celld settings, by prefix (celld's `REMOVED_PREFIX`):
/// `CELLD_VAR_<NAME>` set a Worker var.
const REMOVED_ENV_PREFIXES: &[(&str, &str)] = &[("CELLD_VAR_", "0.5.0")];

/// celld's per-fleet operator commands, the only ones an App's operator may
/// run through organismd. The rest would bypass organismd (`deploy`, `dev`)
/// or act on something other than the App's Fleet (`connect`, `token`, …).
/// `d1` is left out: it always reads a project directory from disk.
const OPERATOR_COMMANDS: &[&str] = &["cell", "diagnose", "kv", "queue", "r2"];

/// Flags that choose the Fleet; organismd sets them to the App's own.
const FLEET_FLAGS: &[&str] = &["--bucket", "--endpoint", "--region"];

/// Flags that read or write a file, or stdin, on the host running celld.
/// Through organismd that is the daemon's host, not the operator's.
const FILE_FLAGS: &[&str] = &["--path", "--file", "--pipe"];

/// `celld kv bulk get` options that take a value, so their value isn't
/// mistaken for its optional output FILE.
const KV_VALUE_FLAGS: &[&str] = &[
    "--after",
    "--limit",
    "--prefix",
    "--ttl",
    "--expiration-ttl",
    "--expiration",
    "--metadata",
];

/// The only environment any celld process (a Node, `celld deploy`, or an
/// operator command) inherits from organismd: enough to find programs and
/// trust TLS certificates. The rest, such as the API token, the secrets
/// identity, or any other credential in the daemon's environment, must never
/// reach it.
pub(crate) const INHERITED_ENV: &[&str] = &[
    "PATH",
    "HOME",
    "TMPDIR",
    "SSL_CERT_FILE",
    "SSL_CERT_DIR",
    "NIX_SSL_CERT_FILE",
];

/// Checks that `args` run an operator command against the Fleet organismd
/// names, rather than one they pick themselves, and touch no file on the
/// daemon's host.
pub fn check_operator_args(args: &[String]) -> Result<(), String> {
    let Some(command) = args.first() else {
        return Err(format!(
            "args: name a celld operator command ({})",
            OPERATOR_COMMANDS.join(", ")
        ));
    };
    if command == "d1" {
        return Err(
            "args: `celld d1` reads a project directory from disk, and file arguments aren't supported remotely"
                .to_string(),
        );
    }
    if !OPERATOR_COMMANDS.contains(&command.as_str()) {
        return Err(format!(
            "args: `celld {command}` is not an operator command organismd runs; use one of {}",
            OPERATOR_COMMANDS.join(", ")
        ));
    }
    let is = |arg: &str, flags: &[&str]| {
        flags.iter().any(|flag| {
            arg == *flag
                || arg
                    .strip_prefix(flag)
                    .is_some_and(|rest| rest.starts_with('='))
        })
    };
    if let Some(flag) = args.iter().find(|arg| is(arg, FLEET_FLAGS)) {
        return Err(format!(
            "args: {flag} is set by organismd to the App's own Fleet; leave it out"
        ));
    }
    if let Some(flag) = args.iter().find(|arg| is(arg, FILE_FLAGS)) {
        return Err(format!(
            "args: {flag} reads or writes a file on organismd's host; file arguments aren't supported remotely"
        ));
    }
    let words: Vec<&str> = args.iter().map(String::as_str).collect();
    match words.as_slice() {
        ["kv", "bulk", verb @ ("put" | "delete"), ..] => {
            return Err(format!(
                "args: `celld kv bulk {verb}` reads a FILE on organismd's host; file arguments aren't supported remotely"
            ));
        }
        ["kv", "bulk", "get", _namespace, rest @ ..] => {
            let mut rest = rest.iter();
            while let Some(arg) = rest.next() {
                if KV_VALUE_FLAGS.contains(arg) {
                    rest.next();
                } else if !arg.starts_with('-') {
                    return Err(format!(
                        "args: `celld kv bulk get` would write {arg} on organismd's host; file arguments aren't supported remotely, so leave it out to get the export on stdout"
                    ));
                }
            }
        }
        _ => {}
    }
    Ok(())
}

/// Makes the child die with organismd and live in its own process group, so
/// only organismd decides when it stops.
pub(crate) fn supervise(command: &mut Command, sandbox: Option<Ruleset>) {
    // A terminal's Ctrl-C reaches its whole foreground process group. A
    // child in its own group is stopped only by organismd, which picks the
    // path that suits it.
    command.process_group(0);
    // macOS has no parent-death signal, so there a child outlives an
    // organismd that dies without stopping it.
    #[cfg(target_os = "linux")]
    let supervisor = std::process::id() as libc::pid_t;
    // SAFETY: the closure only makes async-signal-safe syscalls. The kernel
    // kills the child if organismd dies without stopping it; the parent check
    // closes the race where organismd exits between fork and prctl.
    #[cfg(target_os = "linux")]
    unsafe {
        command.pre_exec(move || {
            if libc::prctl(libc::PR_SET_PDEATHSIG, libc::SIGKILL) == -1 {
                return Err(std::io::Error::last_os_error());
            }
            if libc::getppid() != supervisor {
                return Err(std::io::Error::from_raw_os_error(libc::ESRCH));
            }
            Ok(())
        });
    }
    // After the parent-death signal, so a Node organismd lost dies however
    // it was confined. Never reached off Linux: organismd refuses to start
    // with `sandbox.mode` `landlock` there.
    if let Some(ruleset) = sandbox {
        // SAFETY: the closure makes only syscalls and allocates nothing.
        unsafe {
            command.pre_exec(crate::sandbox::confinement(ruleset));
        }
    }
}

/// The [`INHERITED_ENV`] variables set in organismd's own environment, with
/// their values.
pub(crate) fn inherited_env() -> impl Iterator<Item = (&'static str, OsString)> {
    INHERITED_ENV
        .iter()
        .filter_map(|key| Some((*key, std::env::var_os(key)?)))
}

/// `program`, celld, with none of organismd's environment but
/// [`INHERITED_ENV`]; the caller adds everything else explicitly.
fn celld_command(program: &Path) -> Command {
    let mut command = Command::new(program);
    command.env_clear().envs(inherited_env());
    command
}

/// celld's absolute path, found on `PATH` with its symlinks resolved, so
/// organismd checks, confines and runs that one binary.
pub fn locate() -> anyhow::Result<PathBuf> {
    let path = std::env::var_os("PATH").unwrap_or_default();
    let found = std::env::split_paths(&path)
        .map(|dir| dir.join("celld"))
        .find(|candidate| {
            std::fs::metadata(candidate)
                .is_ok_and(|metadata| metadata.is_file() && metadata.mode() & 0o111 != 0)
        })
        .context("find celld on PATH; is celld installed?")?;
    found
        .canonicalize()
        .with_context(|| format!("resolve celld at {}", found.display()))
}

/// A Node's memory limit, in MB: its share of the host's memory budget.
pub const MAX_RSS_ENV: &str = "CELLD_MAX_RSS_MB";
/// A Node's placement weight: its share of the host's cells.
pub const PLACEMENT_WEIGHT_ENV: &str = "CELLD_PLACEMENT_WEIGHT";
/// celld's epoch GC grace, in seconds. Not controlled: the daemon config's
/// `celld.ltxRetentionSeconds` sets it only for an App whose `env` doesn't.
pub const LTX_RETENTION_ENV: &str = "CELLD_LTX_RETENTION_SECS";
/// Seconds after which celld evicts an idle cell, which then hibernates.
/// Not controlled: the daemon config's `celld.idleEvictSeconds` sets it only
/// for an App whose `env` doesn't.
pub const IDLE_EVICT_ENV: &str = "CELLD_IDLE_EVICT_S";
/// celld's hard cap on resident cells, enforced at admission. Not controlled:
/// the daemon config's `celld.maxResidentCells` sets it only for an App whose
/// `env` doesn't.
pub const MAX_RESIDENT_CELLS_ENV: &str = "CELLD_MAX_RESIDENT_CELLS";
/// celld's request body limit, in bytes, for a public Worker request or a
/// direct Durable Object request. Not controlled: the daemon config's
/// `celld.maxRequestBodyBytes` sets it only for an App whose `env` doesn't.
pub const MAX_REQUEST_BODY_ENV: &str = "CELLD_MAX_REQUEST_BODY_BYTES";
/// A Node's lease lifetime, in milliseconds, which a fenced Node's restart
/// waits out. Not controlled: an App's `env` may set it.
pub const TTL_ENV: &str = "CELLD_TTL_MS";
/// celld's default for [`TTL_ENV`] (`machine.rs` and `actor.rs`,
/// `positive_or("CELLD_TTL_MS", 10_000)`).
pub const DEFAULT_TTL: Duration = Duration::from_millis(10_000);

/// How often, in seconds, a Node re-reads the Fleet's selector on its own
/// (`CELLD_DEPLOY_POLL_S`): about a century, so it never does in practice.
/// Between a Commit's first and last deploy the selector may name a member
/// the App doesn't serve, so a Node adopts a Deployment only when organismd's forced
/// `POST /reload` asks it to. celld adds it to tokio's `Instant` for its
/// pointer watcher's interval, which a far larger value would overflow.
const DEPLOY_POLL_S: u64 = 100 * 365 * 24 * 60 * 60;
const DEPLOY_POLL_ENV: &str = "CELLD_DEPLOY_POLL_S";

/// How celld proves a write durable (`CELLD_DURABILITY`): `bucket` always
/// waits for the bucket. celld's default, `fleet`, adds nothing on a
/// one-Node Fleet but a "no peer is available" line every 5 minutes, and
/// during a Roll could leave acknowledged writes on the followers' disks,
/// whose data directories organismd deletes. A `bucket` Node takes over
/// from a `fleet` one, so a Node switches at its next start.
const DURABILITY: &str = "bucket";
const DURABILITY_ENV: &str = "CELLD_DURABILITY";

/// Further settings organism sets on each Node itself: its resource share,
/// its shutdown bound, which organismd's own stop grace follows, how often
/// it polls the selector, its durability, and the data directory and
/// re-exec identity celld manages.
const NODE_ENV: &[&str] = &[
    MAX_RSS_ENV,
    PLACEMENT_WEIGHT_ENV,
    DEPLOY_POLL_ENV,
    DURABILITY_ENV,
    "CELLD_REEXEC_PROBE_SIGNING_KEY",
    "CELLD_SHUTDOWN_TOTAL_MS",
    "CELLD_TEST_DATA_DIR",
];

/// celld's exit status for a Node fenced out of, or no longer sure of, its
/// authority.
pub const EXIT_FENCED: i32 = 3;
/// celld's exit status for a Node that rotated its credentials and asks its
/// supervisor to start it again.
pub const EXIT_REEXEC: i32 = 75;

/// Whether organism controls the environment variable `key`, so an App may
/// not set it: its storage (every `AWS_` setting, which carries the bucket
/// credentials), listeners, identity, data directories, resource share, and
/// the host's container engine.
pub fn controlled_env(key: &str) -> bool {
    key.starts_with("AWS_")
        || CONTROLLED_ENV.contains(&key)
        || NODE_ENV.contains(&key)
        || container_env::controlled(key)
}

/// The celld release that removed the setting `key` ([`REMOVED_ENV`]), or
/// the family it belongs to, if it was removed.
pub fn removed_env(key: &str) -> Option<&'static str> {
    REMOVED_ENV
        .iter()
        .find(|(name, _)| *name == key)
        .or_else(|| (REMOVED_ENV_PREFIXES.iter()).find(|(prefix, _)| key.starts_with(prefix)))
        .map(|(_, release)| *release)
}

/// Refuses to run against any celld but the pinned release, because the
/// operator HTTP API organismd relies on is alpha (ADR 0001).
pub async fn check_version(
    program: &Path,
    pinned: &str,
    sandbox: Option<Ruleset>,
) -> anyhow::Result<()> {
    let mut command = celld_command(program);
    command.arg("version").stdin(Stdio::null());
    // Confined as a Node is, so a host where celld can't run in the sandbox
    // refuses to start rather than failing every Node.
    let confined = sandbox.is_some();
    supervise(&mut command, sandbox);
    let output = command
        .output()
        .await
        .with_context(|| format!("run `{} version`", program.display()))?;
    if !output.status.success() && confined {
        bail!(
            "`celld version` failed in the sandbox ({}): {}; check `journalctl -k` for Landlock denials and add what celld needs to sandbox.readPaths, or set sandbox.mode to \"none\"",
            output.status,
            String::from_utf8_lossy(&output.stderr).trim()
        );
    }
    if !output.status.success() {
        bail!(
            "`celld version` failed ({}): {}",
            output.status,
            String::from_utf8_lossy(&output.stderr).trim()
        );
    }
    // On macOS celld also logs an allocator warning to stdout, before or
    // after the version line.
    let stdout = String::from_utf8_lossy(&output.stdout);
    let found = stdout
        .lines()
        .find_map(|line| line.trim().strip_prefix("celld "))
        .unwrap_or(stdout.trim());
    if found != pinned {
        bail!(
            "celld on PATH is version {found}, but the config pins {pinned}; install celld {pinned} or change celld.version"
        );
    }
    Ok(())
}

/// Why `celld d1 migrations apply` failed: the migration file it was
/// applying, when known, and celld's error.
#[derive(Debug)]
pub struct MigrationFailure {
    pub file: Option<String>,
    pub error: String,
    /// The files celld applied before it failed, which stay applied.
    pub applied: Vec<String>,
}

/// Spawns and stops Nodes for one Organism.
pub struct Celld {
    /// celld's absolute path ([`locate`]).
    program: PathBuf,
    endpoint: Option<String>,
    region: String,
    /// The bucket credentials each App's celld processes hold.
    credentials: Arc<AppCredentials>,
    /// The bound on a draining Node, set on every Node.
    shutdown_ms: u64,
    stop_grace: Duration,
    /// The bound on one `celld deploy`, image pulls and uploads included.
    deploy_timeout: Duration,
    /// The host's container engine settings.
    containers: ContainerEnv,
}

/// Everything that distinguishes one Node from another on this host.
pub struct NodeSpec {
    pub app: String,
    pub name: String,
    pub id: String,
    pub generation: u64,
    /// The fleet bucket spec, `<bucket>/<app>`.
    pub bucket: String,
    pub public: SocketAddr,
    /// The daemon-selected loopback operator listener, not celld's stdout.
    pub operator: SocketAddr,
    pub data_dir: PathBuf,
    /// The App's own environment for the Node, on top of what organism sets.
    pub env: Vec<(String, String)>,
    /// The bucket credentials the Node holds: its App's.
    pub credentials: Credentials,
    /// The Node's Landlock ruleset, which it enforces on itself before it
    /// execs celld; `None` runs it unconfined (`sandbox.mode` `none`).
    pub sandbox: Option<Ruleset>,
    /// Where the Node's output is kept for `GET /apps/{name}/logs`: its
    /// App's.
    pub logs: Arc<AppLogs>,
}

impl Celld {
    pub fn new(
        config: &Config,
        program: PathBuf,
        credentials: Arc<AppCredentials>,
    ) -> anyhow::Result<Self> {
        let shutdown_ms = match std::env::var("CELLD_SHUTDOWN_TOTAL_MS") {
            Ok(value) => value
                .parse()
                .context("CELLD_SHUTDOWN_TOTAL_MS must be a number of milliseconds")?,
            Err(_) => DEFAULT_SHUTDOWN_TOTAL_MS,
        };
        Ok(Self {
            program,
            endpoint: config.endpoint.clone(),
            region: config.region.clone(),
            credentials,
            shutdown_ms,
            stop_grace: Duration::from_millis(shutdown_ms) + SHUTDOWN_MARGIN,
            deploy_timeout: Duration::from_secs(config.celld.deploy_timeout_seconds),
            containers: ContainerEnv::resolve(&config.containers, |key| std::env::var(key).ok()),
        })
    }

    /// The bucket credentials each App's celld processes hold.
    pub fn credentials(&self) -> &AppCredentials {
        &self.credentials
    }

    /// The configured S3 endpoint and signing region shared by both runtimes.
    pub(crate) fn storage_location(&self) -> (Option<&str>, &str) {
        (self.endpoint.as_deref(), &self.region)
    }

    /// celld's absolute path, which every celld process runs.
    pub fn program(&self) -> &Path {
        &self.program
    }

    /// Runs `celld deploy --json` on the project in `project`, writing a new
    /// Deployment into the Fleet `bucket` (`<bucket>/<app>`) with its App's
    /// `credentials`, and returns its Version.
    pub async fn deploy(
        &self,
        project: &Path,
        bucket: &str,
        credentials: &Credentials,
    ) -> anyhow::Result<String> {
        let mut command = celld_command(&self.program);
        command.arg("deploy").arg(project).args([
            "--bucket",
            bucket,
            "--region",
            &self.region,
            "--json",
        ]);
        if let Some(endpoint) = &self.endpoint {
            command.args(["--endpoint", endpoint]);
        }
        command
            .envs(credentials.env())
            .envs(self.containers.deploy.iter().cloned())
            .stdin(Stdio::null());
        // Its own process group, so a timeout or a cancelled Commit also
        // stops the engine CLI pulls and saves it runs.
        supervise(&mut command, None);
        let output = process_group::output(command, self.deploy_timeout)
            .await
            .context("run celld deploy")?
            .with_context(|| {
                format!(
                    "celld deploy took longer than {}s (celld.deployTimeoutSeconds)",
                    self.deploy_timeout.as_secs()
                )
            })?;
        if !output.status.success() {
            bail!(
                "celld deploy failed ({}): {}",
                output.status,
                String::from_utf8_lossy(&output.stderr).trim()
            );
        }
        #[derive(serde::Deserialize)]
        struct Deployed {
            version: String,
        }
        let deployed: Deployed = serde_json::from_slice(&output.stdout).with_context(|| {
            format!(
                "read celld deploy's result: {}",
                String::from_utf8_lossy(&output.stdout).trim()
            )
        })?;
        Ok(deployed.version)
    }

    /// Runs `celld d1 migrations apply <database> <project>` against the
    /// Fleet `bucket` (`<bucket>/<app>`) with its App's `credentials`,
    /// unconfined and from the cleared environment as `celld deploy` is,
    /// bounded by `celld.deployTimeoutSeconds`. celld reaches the database
    /// through one of the App's running Nodes, applying and recording each
    /// pending file in one transaction. Returns the files it applied; a
    /// failure names the file celld was applying, from `migrations`, the
    /// project's file names, when its output does.
    pub async fn migrate_d1(
        &self,
        project: &Path,
        database: &str,
        migrations: &[&str],
        bucket: &str,
        credentials: &Credentials,
    ) -> Result<Vec<String>, MigrationFailure> {
        let mut command = celld_command(&self.program);
        command
            .args(["d1", "migrations", "apply", database])
            .arg(project)
            .args(["--bucket", bucket, "--region", &self.region]);
        if let Some(endpoint) = &self.endpoint {
            command.args(["--endpoint", endpoint]);
        }
        command
            .envs(credentials.env())
            .current_dir(project)
            .stdin(Stdio::null());
        supervise(&mut command, None);
        let failed = |file: Option<String>, error: String| MigrationFailure {
            file,
            error,
            applied: Vec::new(),
        };
        let output = process_group::output(command, self.deploy_timeout)
            .await
            .map_err(|error| failed(None, format!("run celld d1: {error:#}")))?
            .ok_or_else(|| {
                failed(
                    None,
                    format!(
                        "celld d1 migrations apply took longer than {}s (celld.deployTimeoutSeconds)",
                        self.deploy_timeout.as_secs()
                    ),
                )
            })?;
        let stderr = String::from_utf8_lossy(&output.stderr);
        let applied: Vec<String> = (stderr.lines())
            .filter_map(|line| line.trim().strip_prefix("Applied "))
            .map(str::to_string)
            .collect();
        if output.status.success() {
            return Ok(applied);
        }
        // celld's error names the file as `apply <file>`.
        let file = (migrations.iter())
            .find(|file| stderr.contains(&format!("apply {file}")))
            .map(|file| file.to_string());
        Err(MigrationFailure {
            applied,
            ..failed(
                file,
                format!("celld d1 failed ({}): {}", output.status, stderr.trim()),
            )
        })
    }

    /// Runs `celld diagnose --json` once against `<bucket>/`[`store_diagnosis::PREFIX`]
    /// with organismd's own `credentials`, unconfined, from the cleared
    /// environment, bounded by [`store_diagnosis::TIMEOUT`]. Never fails:
    /// whatever goes wrong is the diagnosis.
    pub async fn diagnose_store(&self, bucket: &str, credentials: &Credentials) -> StoreDiagnosis {
        let mut command = celld_command(&self.program);
        command
            .arg("diagnose")
            .arg("--json")
            .arg("--bucket")
            .arg(format!("{bucket}/{}", store_diagnosis::PREFIX))
            .args(["--region", &self.region])
            .envs(credentials.env())
            // It bind-checks a Node's listeners; check free ports rather
            // than celld's defaults, which the host may be using.
            .env("CELLD_ADDR", "127.0.0.1:0")
            .env("CELLD_INTERNAL_ADDR", "127.0.0.1:0")
            .current_dir("/")
            .stdin(Stdio::null());
        if let Some(endpoint) = &self.endpoint {
            command.args(["--endpoint", endpoint]);
        }
        supervise(&mut command, None);
        let output = process_group::output(command, store_diagnosis::TIMEOUT).await;
        let at = crate::lease::now_ms();
        match output {
            Ok(Some(output)) => {
                let secrets = [
                    credentials.access_key_id.as_str(),
                    credentials.secret_access_key.as_str(),
                    credentials.session_token.as_deref().unwrap_or_default(),
                ];
                StoreDiagnosis::from_output(&output, at, &secrets)
            }
            Ok(None) => StoreDiagnosis::failed(
                format!(
                    "celld diagnose took longer than {}s",
                    store_diagnosis::TIMEOUT.as_secs()
                ),
                at,
            ),
            Err(error) => StoreDiagnosis::failed(format!("run celld diagnose: {error:#}"), at),
        }
    }

    /// Starts `celld <args>` against one Fleet, `<bucket>/<app>`, with its
    /// App's `credentials` and its output piped. The process leads its own
    /// process group and is killed if the returned child is dropped before
    /// it exits.
    pub fn operator(
        &self,
        bucket: &str,
        args: &[String],
        credentials: &Credentials,
    ) -> anyhow::Result<Child> {
        let mut command = celld_command(&self.program);
        command
            .args(args)
            .envs(credentials.env())
            .env("CELLD_BUCKET", bucket)
            .env("AWS_REGION", &self.region)
            // `diagnose` bind-checks the listeners a Node would use. Nodes
            // get their ports from organismd, so check ports that are free
            // rather than celld's defaults, which the host may be using.
            .env("CELLD_ADDR", "127.0.0.1:0")
            .env("CELLD_INTERNAL_ADDR", "127.0.0.1:0")
            // No daemon directory to resolve a relative path against.
            .current_dir("/")
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true);
        if let Some(endpoint) = &self.endpoint {
            command.env("S3_ENDPOINT", endpoint);
        }
        supervise(&mut command, None);
        command.spawn().context("start celld")
    }

    pub fn spawn(&self, spec: NodeSpec) -> anyhow::Result<Node> {
        if spec.operator.ip() != Ipv4Addr::LOCALHOST || spec.operator.port() == 0 {
            bail!("the Node operator listener must be a loopback address with a port");
        }
        let watch_dir = spec.data_dir.join("watch");
        let asset_cache = spec.data_dir.join("assets");
        let tmp_dir = spec.data_dir.join("tmp");
        for dir in [&watch_dir, &asset_cache, &tmp_dir] {
            std::fs::create_dir_all(dir).with_context(|| format!("create {}", dir.display()))?;
        }

        let mut command = celld_command(&self.program);
        let public = spec.public.to_string();
        let operator = spec.operator.to_string();
        command.args([
            "--no-control-plane",
            "--bucket",
            &spec.bucket,
            "--region",
            &self.region,
            "--listen",
            &public,
            "--internal-listen",
            &operator,
        ]);
        if let Some(endpoint) = &self.endpoint {
            command.args(["--endpoint", endpoint]);
        }
        command
            .envs(spec.env.iter().map(|(key, value)| (key, value)))
            .envs(self.containers.node.iter().cloned())
            .envs(spec.credentials.env())
            .env("CELLD_WATCH", &watch_dir)
            .env("CELLD_NODE", &spec.id)
            .env("CELLD_ASSET_CACHE_DIR", &asset_cache)
            .env("CELLD_SHUTDOWN_TOTAL_MS", self.shutdown_ms.to_string())
            // The Node's own directory is its home and working directory,
            // confined or not, so it writes nowhere else.
            .env("HOME", &spec.data_dir)
            .env("TMPDIR", &tmp_dir)
            .current_dir(&spec.data_dir)
            .env(DEPLOY_POLL_ENV, DEPLOY_POLL_S.to_string())
            .env(DURABILITY_ENV, DURABILITY)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        // The Node is stopped only by organismd, which picks the
        // handoff-preserving path.
        let sandboxed = spec.sandbox.is_some();
        supervise(&mut command, spec.sandbox);
        let mut child = command.spawn().context("start celld")?;
        let pid = child.id().context("celld exited before it was tracked")?;

        let prefix = format!("[{}/{}]", spec.app, spec.name);
        let (announced_tx, announced) = watch::channel(None);
        let (exit_tx, exit) = watch::channel(None);
        let discovery = tokio::spawn(discover_operator(
            pid,
            prefix.clone(),
            spec.operator,
            announced_tx.clone(),
            exit.clone(),
        ));
        let stdout = child.stdout.take().expect("stdout is piped");
        let stderr = child.stderr.take().expect("stderr is piped");
        // stdout includes arbitrary Worker console messages. It is only a
        // log stream, never a source of control-plane addresses.
        let (out_logs, out_node, mut out_parser) =
            (spec.logs.clone(), spec.id.clone(), Parser::default());
        let hydration = Arc::new(Hydration::new(&spec.env, &watch_dir));
        let out_hydration = hydration.clone();
        let stdout = tokio::spawn(pass_through(stdout, prefix.clone(), false, move |line| {
            out_hydration.read(line);
            if let Some(parsed) = out_parser.parse(line) {
                out_logs.push(&out_node, log::Stream::Stdout, parsed);
            }
        }));
        // celld binds its public listener as it starts, so a port that was
        // free when organismd picked it can be taken by then. Name that
        // failure instead of leaving a bare exit code.
        let failure = Arc::new(Mutex::new(None));
        let lost_public_port = Arc::new(AtomicBool::new(false));
        let bind_error = format!("Error: bind --listen {}", spec.public);
        let taken = format!(
            "public port {} was taken by another process before celld could bind it",
            spec.public
        );
        let (failure_sink, lost_sink) = (failure.clone(), lost_public_port.clone());
        let failure_prefix = prefix.clone();
        let (err_logs, err_node, mut err_parser) =
            (spec.logs.clone(), spec.id.clone(), Parser::default());
        let stderr = tokio::spawn(pass_through(stderr, prefix.clone(), true, move |line| {
            if let Some(parsed) = err_parser.parse(line) {
                err_logs.push(&err_node, log::Stream::Stderr, parsed);
            }
            if line == bind_error {
                let message = format!("organism: {taken}");
                let stream = log::Stream::Stderr;
                log_lifecycle(
                    &err_logs,
                    &failure_prefix,
                    &err_node,
                    stream,
                    Level::Error,
                    message,
                );
                *failure_sink.lock().unwrap() = Some(taken.clone());
                lost_sink.store(true, Ordering::SeqCst);
            }
        }));
        let exit_prefix = prefix.clone();
        let (exit_logs, exit_node) = (spec.logs.clone(), spec.id.clone());
        tokio::spawn(async move {
            let status = child.wait().await;
            // Publish the exit only once the Node's last words are read, so a
            // watcher sees why it exited. Output held open by a straggling
            // descendant doesn't hold the exit back for long.
            let _ = tokio::time::timeout(OUTPUT_DRAIN_TIMEOUT, async {
                let _ = stdout.await;
                let _ = stderr.await;
            })
            .await;
            // Every exit goes to stdout, a lost Node to stderr, as before;
            // only the App's logs grade an exit by how it ended.
            let (stream, level, message) = match &status {
                Ok(status) => (
                    log::Stream::Stdout,
                    if status.success() {
                        Level::Info
                    } else {
                        Level::Error
                    },
                    format!("organism: node exited ({status})"),
                ),
                Err(error) => (
                    log::Stream::Stderr,
                    Level::Error,
                    format!("organism: lost the node: {error}"),
                ),
            };
            log_lifecycle(&exit_logs, &exit_prefix, &exit_node, stream, level, message);
            let _ = exit_tx.send(Some(status.ok()));
            discovery.abort();
        });

        Ok(Node {
            name: spec.name,
            id: spec.id,
            generation: spec.generation,
            pid,
            public: spec.public,
            operator: spec.operator,
            prefix,
            env: spec.env,
            started: Instant::now(),
            restarts: 0,
            retired: AtomicBool::new(false),
            announced,
            announced_tx,
            exit,
            failure,
            lost_public_port,
            stop_grace: self.stop_grace,
            health_checks: AtomicU64::new(0),
            health: Mutex::new((0, false)),
            restart: Mutex::new(None),
            sandboxed,
            hydration,
        })
    }
}

/// Logs organismd's word on a Node's lifecycle, its exit or a lost port,
/// to the journal as it always has, on stderr or stdout, and keeps it among
/// the App's logs as a Node line.
fn log_lifecycle(
    logs: &AppLogs,
    prefix: &str,
    node: &str,
    stream: log::Stream,
    level: Level,
    message: String,
) {
    log_line(stream == log::Stream::Stderr, prefix, &message);
    logs.push(
        node,
        stream,
        Parsed {
            level,
            message,
            worker: None,
        },
    );
}

/// One running (or exited) celld process.
pub struct Node {
    pub name: String,
    pub id: String,
    /// Which of its App's Nodes this is; a Roll starts the next one.
    pub generation: u64,
    pub pid: u32,
    pub public: SocketAddr,
    /// The App's own environment the Node started with.
    pub env: Vec<(String, String)>,
    pub started: Instant,
    /// How many Nodes held this Node's place before it, since organismd
    /// last started or changed it on purpose.
    pub restarts: u32,
    /// Whether the Node runs in its own Landlock domain.
    pub sandboxed: bool,
    /// Set once organismd takes the Node out of service on purpose, so it
    /// is neither reported healthy nor restarted.
    retired: AtomicBool,
    /// Fixed before spawn; published only after the Node serves /state or reload.
    operator: SocketAddr,
    /// What organismd's log lines about the Node start with, `[<app>/<name>]`.
    prefix: String,
    /// `operator`, once the Node is verified to serve on it.
    announced: watch::Receiver<Option<SocketAddr>>,
    announced_tx: watch::Sender<Option<SocketAddr>>,
    /// `Some` once the process has exited; the inner value is `None` when its
    /// status couldn't be read.
    exit: watch::Receiver<Option<Option<ExitStatus>>>,
    failure: Arc<Mutex<Option<String>>>,
    lost_public_port: Arc<AtomicBool>,
    stop_grace: Duration,
    /// Numbers each health check as it starts.
    health_checks: AtomicU64,
    /// The newest-started health check that has finished, and its result.
    /// Checks overlap, so an older one finishing late must not overwrite it.
    health: Mutex<(u64, bool)>,
    /// When organismd starts this exited Node's replacement, and the backoff
    /// it waits out until then.
    restart: Mutex<Option<(Instant, Duration)>>,
    /// Its paged cells, fed by its stdout, where celld logs.
    hydration: Arc<Hydration>,
}

/// What a Node reports about itself on celld's `GET /state`. Every figure
/// past the first two is optional, so an older or partial answer still reads.
pub struct NodeState {
    pub owned_cells: u64,
    pub rss_bytes: u64,
    /// The Version of the Deployment the Node serves.
    pub version: Option<String>,
    pub load: NodeLoad,
    /// The cells resident on the Node now.
    pub residents: Option<BTreeSet<String>>,
}

/// A Node's memory, CPU and pressure, and the cells and requests still
/// warming up, as `GET /state` reports them and `/status` passes them on.
#[derive(serde::Serialize, Default)]
#[serde(rename_all = "camelCase")]
pub struct NodeLoad {
    /// RSS less the allocator's slack, which celld sheds on against the
    /// Node's `memoryMb` ceiling.
    pub in_use_bytes: Option<u64>,
    /// The process's CPU use, in percent of one core.
    pub cpu_percent: Option<f64>,
    /// Whether celld's last load sample put the Node under memory pressure.
    pub pressured: Option<bool>,
    /// Whether every memory measurement is below its low watermark.
    pub memory_headroom: Option<bool>,
    /// Why celld is shedding cells, while it is.
    pub shedding: Option<String>,
    /// Cells waiting to activate, and activating now.
    pub restoring: Option<u64>,
    pub activating: Option<u64>,
    /// Requests queued until a cell may become resident.
    pub capacity_waiting: Option<u64>,
}

/// Decodes celld's `GET /state` answer.
fn parse_state(body: &[u8]) -> serde_json::Result<NodeState> {
    #[derive(serde::Deserialize)]
    struct Deployment {
        version: Option<String>,
    }
    #[derive(serde::Deserialize)]
    struct Sample {
        cpu_percent_x100: Option<u64>,
        pressured: Option<bool>,
        memory_headroom: Option<bool>,
    }
    #[derive(serde::Deserialize)]
    struct Snapshot {
        owned_cells: u64,
        rss_bytes: u64,
        deployment: Option<Deployment>,
        in_use_bytes: Option<u64>,
        node_load: Option<Sample>,
        shedding: Option<String>,
        restoring: Option<u64>,
        activating: Option<u64>,
        capacity_waiting: Option<u64>,
        residents: Option<BTreeSet<String>>,
    }
    let snapshot: Snapshot = serde_json::from_slice(body)?;
    let sample = snapshot.node_load;
    let sample = sample.as_ref();
    Ok(NodeState {
        owned_cells: snapshot.owned_cells,
        rss_bytes: snapshot.rss_bytes,
        version: snapshot
            .deployment
            .and_then(|deployment| deployment.version),
        load: NodeLoad {
            in_use_bytes: snapshot.in_use_bytes,
            cpu_percent: sample
                .and_then(|sample| sample.cpu_percent_x100)
                .map(|cpu| cpu as f64 / 100.0),
            pressured: sample.and_then(|sample| sample.pressured),
            memory_headroom: sample.and_then(|sample| sample.memory_headroom),
            shedding: snapshot.shedding,
            restoring: snapshot.restoring,
            activating: snapshot.activating,
            capacity_waiting: snapshot.capacity_waiting,
        },
        residents: snapshot.residents,
    })
}

impl Node {
    /// Whether the Node is running, in service, and its last health check
    /// passed.
    pub fn healthy(&self) -> bool {
        self.running() && !self.retired() && self.health.lock().unwrap().1
    }

    /// Takes the Node out of service before organismd stops it on purpose.
    pub fn retire(&self) {
        self.retired.store(true, Ordering::SeqCst);
    }

    pub fn retired(&self) -> bool {
        self.retired.load(Ordering::SeqCst)
    }

    /// Asks celld's health endpoint on the public listener, records the
    /// answer, and returns it.
    pub async fn check_health(&self) -> bool {
        let check = self.health_checks.fetch_add(1, Ordering::SeqCst) + 1;
        let public = self.public;
        let attempt = async {
            let stream = TcpStream::connect(public).await?;
            let (status, _) =
                crate::http::request(stream, Method::GET, &public.to_string(), HEALTH_PATH, None)
                    .await?;
            anyhow::Ok(status.is_success())
        };
        let healthy = matches!(
            tokio::time::timeout(HEALTH_TIMEOUT, attempt).await,
            Ok(Ok(true))
        );
        let mut health = self.health.lock().unwrap();
        if check > health.0 {
            *health = (check, healthy);
        }
        healthy
    }

    /// Asks the Node to adopt the Fleet's current Deployment and returns the
    /// Version it serves afterwards.
    pub async fn reload(&self) -> anyhow::Result<String> {
        let operator = self.operator;
        let (status, body) =
            operator_request(self.pid, operator, Method::POST, "/reload", RELOAD_TIMEOUT).await?;
        #[derive(serde::Deserialize)]
        struct Reloaded {
            version: Option<String>,
            error: Option<String>,
        }
        let reloaded: Reloaded = serde_json::from_slice(&body).with_context(|| {
            format!(
                "POST /reload answered {status}: {}",
                String::from_utf8_lossy(&body)
            )
        })?;
        if !owns_operator(self.pid, operator) {
            bail!("the Node lost its operator listener during reload");
        }
        match (status.is_success(), reloaded.version) {
            (true, Some(version)) => {
                announce_operator(&self.announced_tx, operator, &self.prefix);
                Ok(version)
            }
            _ => bail!(
                "POST /reload answered {status}: {}",
                reloaded.error.unwrap_or_else(|| "no version".to_string())
            ),
        }
    }

    /// Reads the Node's snapshot from celld's `GET /state`.
    pub async fn state(&self) -> anyhow::Result<NodeState> {
        let operator = self
            .announced_operator()
            .context("its operator listener isn't up yet")?;
        let (status, body) =
            operator_request(self.pid, operator, Method::GET, "/state", STATE_TIMEOUT).await?;
        parse_state(&body)
            .ok()
            .filter(|_| status.is_success())
            .with_context(|| {
                format!(
                    "GET /state answered {status}: {}",
                    String::from_utf8_lossy(&body)
                )
            })
    }

    /// The Node's paged cells and their hydration, read from its own lines
    /// and checked against its `residents` when its state reads.
    pub fn hydration(&self, residents: Option<&BTreeSet<String>>) -> Vec<CellHydration> {
        self.hydration.view(residents)
    }

    /// Records that organismd starts this exited Node's replacement after
    /// `delay`, or, with `None`, that it no longer will.
    pub fn set_restart(&self, delay: Option<Duration>) {
        *self.restart.lock().unwrap() = delay.map(|delay| (Instant::now() + delay, delay));
    }

    /// When organismd starts this exited Node's replacement, and the backoff
    /// it waits out until then.
    pub fn restart(&self) -> Option<(Instant, Duration)> {
        *self.restart.lock().unwrap()
    }

    /// The daemon-selected operator listener, reported once celld serves
    /// its first Deployment.
    pub fn announced_operator(&self) -> Option<SocketAddr> {
        *self.announced.borrow()
    }

    pub fn running(&self) -> bool {
        self.exit.borrow().is_none()
    }

    /// Why the Node failed, when organismd knows the cause.
    pub fn failure(&self) -> Option<String> {
        self.failure.lock().unwrap().clone()
    }

    pub fn set_failure(&self, failure: String) {
        *self.failure.lock().unwrap() = Some(failure);
    }

    /// Whether celld couldn't bind the public port organismd gave it.
    pub fn lost_public_port(&self) -> bool {
        self.lost_public_port.load(Ordering::SeqCst)
    }

    /// Resolves once the process has exited and its output is drained.
    pub async fn exited(&self) {
        let _ = self.exit.clone().wait_for(Option::is_some).await;
    }

    pub fn exit_code(&self) -> Option<i32> {
        self.exit
            .borrow()
            .flatten()
            .and_then(|status| status.code())
    }

    /// Drains the Node: celld's shutdown in `mode`, or SIGTERM, which hands
    /// ownership off, when the operator listener can't take it; then SIGKILL
    /// once the grace period, longer than celld's own shutdown bound, runs
    /// out.
    pub async fn stop(&self, mode: Shutdown) {
        if !self.running() {
            return;
        }
        let requested = match self.announced_operator() {
            Some(operator) => request_shutdown(self.pid, operator, mode).await,
            None => false,
        };
        if requested {
            log_line(
                false,
                &self.prefix,
                &format!("organism: celld accepted {mode:?} shutdown"),
            );
        } else {
            self.signal(libc::SIGTERM);
        }
        let mut exit = self.exit.clone();
        let exited = tokio::time::timeout(self.stop_grace, exit.wait_for(Option::is_some))
            .await
            .is_ok();
        if exited {
            return;
        }
        // The Node leads its own process group, so this also reaches anything
        // it started.
        self.kill_now();
        let _ = exit.wait_for(Option::is_some).await;
    }

    /// Kills the Node's process group at once, with no drain, and waits for
    /// it to exit.
    pub async fn kill(&self) {
        self.kill_now();
        self.exited().await;
    }

    /// Sends SIGKILL to the Node's process group without waiting for it.
    pub fn kill_now(&self) {
        if self.running() {
            // SAFETY: kill has no memory-safety preconditions.
            unsafe {
                libc::kill(-(self.pid as libc::pid_t), libc::SIGKILL);
            }
        }
    }

    fn signal(&self, signal: libc::c_int) {
        if self.running() {
            // SAFETY: kill has no memory-safety preconditions.
            unsafe {
                libc::kill(self.pid as libc::pid_t, signal);
            }
        }
    }
}

/// How a draining Node leaves its Fleet (celld's `ShutdownMode`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Shutdown {
    /// The Node leaves for good: it hands its cells' ownership to the rest
    /// of the Fleet so they stay reachable.
    Handoff,
    /// The same Node starts again at once: it keeps ownership and its local
    /// replicas so it resumes them (`?handoff=preserve`).
    Preserve,
}

async fn request_shutdown(pid: u32, operator: SocketAddr, mode: Shutdown) -> bool {
    let path = match mode {
        Shutdown::Handoff => "/shutdown",
        Shutdown::Preserve => "/shutdown?handoff=preserve",
    };
    operator_request(pid, operator, Method::POST, path, SHUTDOWN_REQUEST_TIMEOUT)
        .await
        .is_ok_and(|(status, _)| status.is_success())
}

/// Sends one request to the Node's operator listener over a connection
/// verified as the Node's, within `timeout`.
async fn operator_request(
    pid: u32,
    operator: SocketAddr,
    method: Method,
    path: &str,
    timeout: Duration,
) -> anyhow::Result<(StatusCode, Bytes)> {
    let what = format!("{method} {path}");
    let attempt = async {
        let stream = node_connection(pid, operator).await?;
        crate::http::request(stream, method, &operator.to_string(), path, None).await
    };
    tokio::time::timeout(timeout, attempt)
        .await
        .with_context(|| format!("{what} timed out"))?
        .context(what)
}

/// Waits for the selected listener to serve a real Deployment. Discovery
/// never reads stdout: a Worker may print anything, including celld's own
/// listener announcement. A failed bind exits through ordinary supervision.
async fn discover_operator(
    pid: u32,
    prefix: String,
    operator: SocketAddr,
    announced: watch::Sender<Option<SocketAddr>>,
    mut exit: watch::Receiver<Option<Option<ExitStatus>>>,
) {
    loop {
        if exit.borrow().is_some() {
            return;
        }
        let serving = operator_request(pid, operator, Method::GET, "/state", STATE_TIMEOUT)
            .await
            .is_ok_and(|(status, body)| {
                status.is_success()
                    && serde_json::from_slice::<serde_json::Value>(&body)
                        .is_ok_and(|state| state["deployment"]["version"].is_string())
                    && owns_operator(pid, operator)
            });
        if serving {
            announce_operator(&announced, operator, &prefix);
            return;
        }
        tokio::select! {
            _ = tokio::time::sleep(Duration::from_millis(200)) => {},
            _ = exit.changed() => return,
        }
    }
}

/// Publishes the verified operator listener, logging it, only once. A
/// suppressed watch notification must not replace a previously established
/// address.
fn announce_operator(
    announced: &watch::Sender<Option<SocketAddr>>,
    operator: SocketAddr,
    prefix: &str,
) {
    let published = announced.send_if_modified(|current| {
        if current.is_some() {
            return false;
        }
        *current = Some(operator);
        true
    });
    if published {
        log_line(
            false,
            prefix,
            &format!("organism: verified operator listener {operator}"),
        );
    }
}

/// Connect first, then prove the *accepted connection*, not just the
/// listening port, belongs to the Node before sending any HTTP bytes. A
/// different process can bind the same port after a listener check; the
/// connected stream itself cannot switch to that process once verified.
async fn node_connection(pid: u32, operator: SocketAddr) -> anyhow::Result<TcpStream> {
    if !owns_operator(pid, operator) {
        bail!("the Node does not own its operator listener");
    }
    let stream = TcpStream::connect(operator).await?;
    let client = stream.local_addr()?;
    let accepted = tokio::time::timeout(OPERATOR_ACCEPT_TIMEOUT, async {
        loop {
            if owns_socket(pid, operator, Some(client)) {
                return true;
            }
            if !owns_operator(pid, operator) {
                return false;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap_or(false);
    if !accepted {
        bail!("the Node did not accept its operator connection");
    }
    Ok(stream)
}

/// Checks the Node's own descriptors for its loopback operator socket: the
/// listener, or with `client` the accepted (ESTABLISHED) connection from it.
/// Checking the accepted socket by both endpoint ports ensures a port rebind
/// between the listener check and connect cannot redirect the request.
fn owns_operator(pid: u32, operator: SocketAddr) -> bool {
    owns_socket(pid, operator, None)
}

fn owns_socket(pid: u32, operator: SocketAddr, client: Option<SocketAddr>) -> bool {
    let SocketAddr::V4(address) = operator else {
        return false;
    };
    if *address.ip() != Ipv4Addr::LOCALHOST {
        return false;
    }
    let peer = match client {
        Some(SocketAddr::V4(peer)) if *peer.ip() == Ipv4Addr::LOCALHOST => Some(peer.port()),
        Some(_) => return false,
        None => None,
    };
    owns_loopback_socket(pid, operator.port(), peer)
}

/// Linux exposes the socket inode, local/remote addresses and state in the
/// Node's network namespace, and its open descriptors under /proc.
#[cfg(target_os = "linux")]
fn owns_loopback_socket(pid: u32, port: u16, peer: Option<u16>) -> bool {
    let remote = peer
        .map(|peer| format!("0100007F:{peer:04X}"))
        .unwrap_or_default();
    let Ok(sockets) = std::fs::read_to_string(format!("/proc/{pid}/net/tcp")) else {
        return false;
    };
    let local = format!("0100007F:{port:04X}");
    let state = if peer.is_some() { "01" } else { "0A" };
    let inodes: Vec<&str> = sockets
        .lines()
        .filter_map(|line| {
            let fields: Vec<&str> = line.split_whitespace().collect();
            (fields.get(1) == Some(&local.as_str())
                && fields.get(3) == Some(&state)
                && (peer.is_none() || fields.get(2) == Some(&remote.as_str())))
            .then(|| fields.get(9).copied())
            .flatten()
        })
        .collect();
    if inodes.is_empty() {
        return false;
    }
    std::fs::read_dir(format!("/proc/{pid}/fd"))
        .ok()
        .into_iter()
        .flatten()
        .filter_map(Result::ok)
        .filter_map(|entry| std::fs::read_link(entry.path()).ok())
        .any(|link| {
            inodes
                .iter()
                .any(|inode| link == std::path::Path::new(&format!("socket:[{inode}]")))
        })
}

/// macOS describes each of the Node's descriptors through libproc: its
/// `PROC_PIDLISTFDS` list, then `PROC_PIDFDSOCKETINFO` for each socket.
#[cfg(target_os = "macos")]
fn owns_loopback_socket(pid: u32, port: u16, peer: Option<u16>) -> bool {
    use std::mem::size_of;

    // `struct socket_fdinfo` from <sys/proc_info.h>, read at the offsets of
    // the fields this needs: `psi.soi_kind`, then in `psi.soi_proto.pri_tcp`
    // the `tcpsi_ini` ports (network order), `insi_vflag`, the IPv4
    // addresses inside `insi_faddr`/`insi_laddr`, and `tcpsi_state`.
    #[repr(C, align(8))]
    struct SocketFdInfo([u8; 792]);
    const SOI_KIND: usize = 256;
    const FPORT: usize = 264;
    const LPORT: usize = 268;
    const VFLAG: usize = 288;
    const FADDR4: usize = 308;
    const LADDR4: usize = 324;
    const TCP_STATE: usize = 344;
    const SOCKINFO_TCP: i32 = 2;
    const INI_IPV4: u8 = 1;
    const TSI_S_LISTEN: i32 = 1;
    const TSI_S_ESTABLISHED: i32 = 4;
    const PROC_PIDFDSOCKETINFO: libc::c_int = 3;
    const PROX_FDTYPE_SOCKET: u32 = 2;

    let pid = pid as libc::c_int;
    // SAFETY: a null buffer asks only for the size the list needs.
    let needed =
        unsafe { libc::proc_pidinfo(pid, libc::PROC_PIDLISTFDS, 0, std::ptr::null_mut(), 0) };
    if needed <= 0 {
        return false;
    }
    // Room for descriptors opened since the size was taken.
    let capacity = needed as usize / size_of::<libc::proc_fdinfo>() + 32;
    let mut fds = vec![
        libc::proc_fdinfo {
            proc_fd: 0,
            proc_fdtype: 0,
        };
        capacity
    ];
    // SAFETY: the buffer holds `capacity` proc_fdinfo entries.
    let filled = unsafe {
        libc::proc_pidinfo(
            pid,
            libc::PROC_PIDLISTFDS,
            0,
            fds.as_mut_ptr().cast(),
            (capacity * size_of::<libc::proc_fdinfo>()) as libc::c_int,
        )
    };
    if filled <= 0 {
        return false;
    }
    fds.truncate(filled as usize / size_of::<libc::proc_fdinfo>());

    let state = if peer.is_some() {
        TSI_S_ESTABLISHED
    } else {
        TSI_S_LISTEN
    };
    fds.iter()
        .filter(|fd| fd.proc_fdtype == PROX_FDTYPE_SOCKET)
        .any(|fd| {
            let mut info = SocketFdInfo([0; 792]);
            // SAFETY: the buffer is a whole, suitably aligned socket_fdinfo.
            let written = unsafe {
                libc::proc_pidfdinfo(
                    pid,
                    fd.proc_fd,
                    PROC_PIDFDSOCKETINFO,
                    info.0.as_mut_ptr().cast(),
                    size_of::<SocketFdInfo>() as libc::c_int,
                )
            };
            if written as usize != size_of::<SocketFdInfo>() {
                return false;
            }
            let bytes = &info.0;
            let int = |at: usize| i32::from_ne_bytes(bytes[at..at + 4].try_into().unwrap());
            let port_at = |at: usize| u16::from_be_bytes([bytes[at], bytes[at + 1]]);
            let loopback = Ipv4Addr::LOCALHOST.octets();
            int(SOI_KIND) == SOCKINFO_TCP
                && bytes[VFLAG] & INI_IPV4 != 0
                && int(TCP_STATE) == state
                && bytes[LADDR4..LADDR4 + 4] == loopback
                && port_at(LPORT) == port
                && peer.is_none_or(|peer| {
                    bytes[FADDR4..FADDR4 + 4] == loopback && port_at(FPORT) == peer
                })
        })
}

#[cfg(test)]
mod tests {
    use tokio::io::{AsyncBufReadExt as _, BufReader};

    use super::*;

    /// celld 0.6.3's `GET /state`, trimmed to what organismd reads and a
    /// few fields it ignores.
    #[test]
    fn a_node_s_state_carries_its_memory_cpu_and_pressure() {
        let state = parse_state(
            br#"{"ownership":"active","owned_cells":3,"restoring":2,"activating":1,
                "activation_waiting":0,"capacity_waiting":4,"shedding":"memory",
                "rss_bytes":2000,"in_use_bytes":1500,"cgroup_working_set_bytes":null,
                "node_load":{"sampled_ms":1,"rss_bytes":2000,"cpu_percent_x100":12345,
                "pressured":true,"memory_headroom":false,"shed_cells":2,"restoring":2},
                "deployment":{"version":"v1"},"residents":["a"]}"#,
        )
        .unwrap();
        assert_eq!((state.owned_cells, state.rss_bytes), (3, 2000));
        assert_eq!(state.version.as_deref(), Some("v1"));
        assert_eq!(state.load.in_use_bytes, Some(1500));
        assert_eq!(state.load.cpu_percent, Some(123.45));
        assert_eq!(state.load.pressured, Some(true));
        assert_eq!(state.load.memory_headroom, Some(false));
        assert_eq!(state.load.shedding.as_deref(), Some("memory"));
        assert_eq!(state.load.restoring, Some(2));
        assert_eq!(state.load.activating, Some(1));
        assert_eq!(state.load.capacity_waiting, Some(4));
        assert_eq!(state.residents, Some(BTreeSet::from(["a".to_string()])));
    }

    /// An older or partial `GET /state` still reads, without the figures it
    /// leaves out.
    #[test]
    fn a_node_s_state_without_the_newer_fields_still_reads() {
        let state =
            parse_state(br#"{"owned_cells":1,"rss_bytes":10,"shedding":null,"node_load":null}"#)
                .unwrap();
        assert_eq!((state.owned_cells, state.rss_bytes), (1, 10));
        assert_eq!(state.version, None);
        assert_eq!(state.load.in_use_bytes, None);
        assert_eq!(state.load.cpu_percent, None);
        assert_eq!(state.load.pressured, None);
        assert_eq!(state.load.memory_headroom, None);
        assert_eq!(state.load.shedding, None);
        assert_eq!(state.load.restoring, None);
        assert_eq!(state.load.activating, None);
        assert_eq!(state.load.capacity_waiting, None);
        assert_eq!(state.residents, None);
        assert!(parse_state(b"not json").is_err());
    }

    /// celld 0.6.3's pointer watcher (`start_pointer_watcher`) builds its
    /// interval as `interval_at(Instant::now() + period, period)` and delays
    /// missed ticks by another `period`; neither may overflow.
    #[tokio::test]
    async fn the_deploy_poll_interval_fits_celld_s_pointer_watcher() {
        let period = Duration::from_secs(DEPLOY_POLL_S);
        let now = tokio::time::Instant::now();
        assert!(now.into_std().checked_add(period * 2).is_some());
        let mut tick = tokio::time::interval_at(now + period, period);
        tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        let fired = tokio::time::timeout(Duration::from_millis(50), tick.tick()).await;
        assert!(fired.is_err(), "the interval fired at once");
    }

    /// Only run in a child of the peer-ownership test, never in a normal
    /// test process. The separate pid stands in for a listener that rebound
    /// a selected operator port after the original listener closed.
    #[test]
    fn foreign_operator_for_peer_check() {
        let Ok(port) = std::env::var("ORGANISM_TEST_FOREIGN_OPERATOR_PORT") else {
            return;
        };
        let listener =
            std::net::TcpListener::bind((Ipv4Addr::LOCALHOST, port.parse::<u16>().unwrap()))
                .unwrap();
        // libtest writes its test header to stdout, sometimes on the same
        // line as a test's output. Keep the handshake on a separate pipe.
        eprintln!("foreign ready");
        let (mut accepted, _) = listener.accept().unwrap();
        eprintln!("foreign accepted");
        accepted
            .set_read_timeout(Some(Duration::from_secs(30)))
            .unwrap();
        let mut byte = [0];
        assert_eq!(std::io::Read::read(&mut accepted, &mut byte).unwrap(), 0);
    }

    #[tokio::test]
    async fn a_rebound_operator_port_is_not_a_node_connection() {
        let original = std::net::TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        let operator = original.local_addr().unwrap();
        let pid = std::process::id();
        assert!(owns_operator(pid, operator));
        drop(original);

        let mut child = Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "celld::tests::foreign_operator_for_peer_check",
                "--nocapture",
            ])
            .env(
                "ORGANISM_TEST_FOREIGN_OPERATOR_PORT",
                operator.port().to_string(),
            )
            .stdout(Stdio::null())
            .stderr(Stdio::piped())
            .kill_on_drop(true)
            .spawn()
            .unwrap();
        let mut output = BufReader::new(child.stderr.take().unwrap()).lines();
        let ready = async {
            loop {
                let line = output
                    .next_line()
                    .await?
                    .context("foreign listener exited before bind")?;
                if line == "foreign ready" {
                    break;
                }
            }
            anyhow::Ok(())
        };
        tokio::time::timeout(Duration::from_secs(30), ready)
            .await
            .expect("foreign listener did not start within 30s")
            .unwrap();
        let stream = TcpStream::connect(operator).await.unwrap();
        let accepted = async {
            loop {
                let line = output
                    .next_line()
                    .await?
                    .context("foreign listener exited before accept")?;
                if line == "foreign accepted" {
                    break;
                }
            }
            anyhow::Ok(())
        };
        tokio::time::timeout(Duration::from_secs(30), accepted)
            .await
            .expect("foreign listener did not accept within 30s")
            .unwrap();
        let client = stream.local_addr().unwrap();
        assert!(owns_socket(child.id().unwrap(), operator, Some(client)));
        assert!(!owns_socket(pid, operator, Some(client)));
        drop(stream);
        assert!(
            tokio::time::timeout(Duration::from_secs(30), child.wait())
                .await
                .expect("foreign listener did not exit within 30s")
                .unwrap()
                .success()
        );
    }

    #[test]
    fn operator_args_keep_to_the_apps_fleet() {
        let args = |args: &[&str]| args.iter().map(|arg| arg.to_string()).collect::<Vec<_>>();
        assert!(check_operator_args(&args(&["kv", "get", "ns", "key"])).is_ok());
        assert!(check_operator_args(&args(&["diagnose", "--json"])).is_ok());
        assert!(
            check_operator_args(&args(&["cell", "gc", "--dry-run", "--grace-secs", "3600"]))
                .is_ok()
        );
        assert!(check_operator_args(&args(&[])).is_err());
        assert!(check_operator_args(&args(&["deploy", "."])).is_err());
        assert!(check_operator_args(&args(&["kv", "list", "ns", "--bucket", "other"])).is_err());
        assert!(check_operator_args(&args(&["kv", "list", "ns", "--region=eu"])).is_err());
        assert!(check_operator_args(&args(&["kv", "get", "ns", "--bucketed"])).is_ok());
        assert!(
            check_operator_args(&args(&["d1", "execute", "db", "--command", "select 1"])).is_err()
        );
    }

    #[test]
    fn operator_args_touch_no_daemon_file() {
        let args = |args: &[&str]| args.iter().map(|arg| arg.to_string()).collect::<Vec<_>>();
        for refused in [
            &["kv", "put", "ns", "key", "--path", "/proc/self/environ"][..],
            &["r2", "put", "bucket", "key", "--file", "/etc/passwd"],
            &["r2", "put", "bucket", "key", "--path=/etc/passwd"],
            &["r2", "put", "bucket", "key", "--pipe"],
            &["kv", "bulk", "put", "ns", "seed.json"],
            &["kv", "bulk", "delete", "ns", "keys.json"],
            &["kv", "bulk", "get", "ns", "out.json"],
            &["kv", "bulk", "get", "ns", "--prefix", "a", "out.json"],
        ] {
            let error = check_operator_args(&args(refused)).unwrap_err();
            assert!(
                error.contains("aren't supported remotely"),
                "{refused:?}: {error}"
            );
        }
        assert!(check_operator_args(&args(&["kv", "bulk", "get", "ns", "--prefix", "a"])).is_ok());
        assert!(check_operator_args(&args(&["kv", "put", "ns", "key", "value"])).is_ok());
    }
}
