//! Integration harness shared by every organismd API test.
//!
//! Tests run inside `devenv test` (or `devenv shell` with `devenv up`), which
//! puts the pinned celld and the MinIO client on PATH and runs MinIO as a
//! service. MinIO is not a celld-qualified backend: record behavior that
//! differs from qualified backends as a known gap rather than working around it.

// Each integration test binary compiles this module separately and uses only
// part of it.
#![allow(dead_code)]

mod celld;
mod daemon;
mod ndjson;
mod process;
mod proxy;
mod public;
mod tailscale;
mod workers;

#[allow(unused_imports)]
pub use celld::GatedCelld;
// Not every test binary drives a daemon.
#[allow(unused_imports)]
pub use daemon::{Daemon, DaemonConfig, HttpResponse, http_get, only_worker, try_http_get};
#[allow(unused_imports)]
pub use ndjson::Ndjson;
#[allow(unused_imports)]
pub use process::{
    child_pids, process_alive, process_args, process_environ, process_no_new_privs, process_state,
    signal,
};
#[allow(unused_imports)]
pub use proxy::Proxy;
#[allow(unused_imports)]
pub use public::{FakePublic, pingap_routes};
#[allow(unused_imports)]
pub use tailscale::{ACCESS_TOKEN, CLIENT_SECRET, FakeTailscaleApi, FakeTailscaled, which};
#[allow(unused_imports)]
pub use workers::{counter, greeter};

use std::env;
use std::io::Write as _;
use std::path::Path;
use std::process::{Command, Output, Stdio};
use std::sync::atomic::{AtomicU32, Ordering};
use std::thread;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

/// The celld version organismd is pinned to.
pub const CELLD_VERSION: &str = "0.6.3";

/// The `mc` alias the harness defines for the devenv MinIO service.
const MC_ALIAS: &str = "local";

const READY_TIMEOUT: Duration = Duration::from_secs(30);

/// Connection details for the devenv MinIO service.
#[derive(Clone, Debug)]
pub struct Minio {
    pub endpoint: String,
    pub access_key: String,
    pub secret_key: String,
    pub region: String,
}

pub struct Harness {
    pub minio: Minio,
    /// The test's name: libtest names each test's thread after it.
    name: String,
    started: Instant,
}

impl Harness {
    /// Host budget for test Nodes. CI needs room for the shared job cgroup's
    /// Nix and Cargo working set; local tests keep the smaller default.
    pub fn memory_budget_mb() -> u64 {
        env::var("ORGANISM_TEST_MEMORY_MB")
            .map(|value| {
                value
                    .parse()
                    .expect("ORGANISM_TEST_MEMORY_MB must be a number")
            })
            .unwrap_or(2048)
    }

    /// Connects to the devenv MinIO service and waits until it serves requests.
    pub fn start() -> Self {
        let started = Instant::now();
        let minio = Minio {
            endpoint: format!("http://127.0.0.1:{}", require_env("MINIO_PORT")),
            access_key: require_env("MINIO_ROOT_USER"),
            secret_key: require_env("MINIO_ROOT_PASSWORD"),
            region: require_env("MINIO_REGION"),
        };
        wait_for_minio();
        Self {
            minio,
            name: thread::current().name().unwrap_or_default().to_string(),
            started,
        }
    }

    /// Creates a bucket no other test shares. It is deleted, with its contents,
    /// when the returned value drops.
    pub fn bucket(&self) -> TestBucket {
        let name = unique_bucket_name();
        let output = mc(&["mb", &format!("{MC_ALIAS}/{name}")]);
        assert_success("mc mb", &output);
        TestBucket { name }
    }

    /// A `celld` command resolved from PATH, which devenv pins.
    pub fn celld(&self) -> Command {
        Command::new("celld")
    }
}

impl Drop for Harness {
    fn drop(&mut self) {
        // libtest captures `eprintln!` output of passing tests, so write the
        // timing straight to stderr where the CI log shows it.
        let elapsed = self.started.elapsed().as_secs_f64();
        let _ = writeln!(std::io::stderr(), "TIMING {} {elapsed:.1}s", self.name);
    }
}

/// What [`TestBucket::allows`] asks of a key.
#[derive(Clone, Copy, Debug)]
pub enum KeyAccess {
    Write,
    Read,
    List,
    Delete,
}

/// A bucket owned by one test.
#[derive(Debug)]
pub struct TestBucket {
    pub name: String,
}

impl TestBucket {
    /// Whether the bucket currently exists in MinIO.
    pub fn exists(&self) -> bool {
        bucket_exists(&self.name)
    }

    /// Every object key under `prefix/`, relative to the bucket.
    pub fn keys(&self, prefix: &str) -> Vec<String> {
        let root = format!("{MC_ALIAS}/{}/", self.name);
        let output = mc(&["find", &format!("{root}{prefix}/")]);
        if !output.status.success() {
            // `mc find` fails for a prefix with no objects.
            return Vec::new();
        }
        String::from_utf8_lossy(&output.stdout)
            .lines()
            .filter_map(|line| line.strip_prefix(&root))
            .map(str::to_string)
            .collect()
    }

    /// Every object key in the bucket.
    pub fn all_keys(&self) -> Vec<String> {
        let root = format!("{MC_ALIAS}/{}/", self.name);
        let output = mc(&["find", &root]);
        assert_success("mc find", &output);
        String::from_utf8_lossy(&output.stdout)
            .lines()
            .filter_map(|line| line.strip_prefix(&root))
            .map(str::to_string)
            .collect()
    }

    /// The object at `key`, if there is one.
    pub fn get(&self, key: &str) -> Option<String> {
        let output = mc(&["cat", &format!("{MC_ALIAS}/{}/{key}", self.name)]);
        output
            .status
            .success()
            .then(|| String::from_utf8_lossy(&output.stdout).into_owned())
    }

    /// Copies a directory of test objects into a Prefix in one mc invocation.
    pub fn mirror(&self, directory: &Path, prefix: &str) {
        let output = mc(&[
            "mirror",
            directory.to_str().expect("test directory is UTF-8"),
            &format!("{MC_ALIAS}/{}/{prefix}/", self.name),
        ]);
        assert_success("mc mirror", &output);
    }

    /// A MinIO user named after this bucket, with MinIO's `readwrite`
    /// policy: every bucket's objects, but no admin API. Removed when the
    /// guard is dropped.
    pub fn user_without_admin(&self) -> MinioUser {
        let user = MinioUser {
            access_key: format!("{}-rw", self.name),
            secret_key: format!("{}-rw-secret", self.name),
        };
        let output = mc(&[
            "admin",
            "user",
            "add",
            MC_ALIAS,
            &user.access_key,
            &user.secret_key,
        ]);
        assert_success("mc admin user add", &output);
        let output = mc(&[
            "admin",
            "policy",
            "attach",
            MC_ALIAS,
            "readwrite",
            "--user",
            &user.access_key,
        ]);
        assert_success("mc admin policy attach", &output);
        user
    }

    /// Every MinIO user organismd issued for this bucket, by access key,
    /// with the resources its policy grants: those whose `organism-` policy
    /// names the bucket.
    pub fn scoped_users(&self) -> Vec<(String, Vec<String>)> {
        let output = mc(&["admin", "user", "list", MC_ALIAS, "--json"]);
        assert_success("mc admin user list", &output);
        let users: Vec<serde_json::Value> = String::from_utf8_lossy(&output.stdout)
            .lines()
            .map(|line| serde_json::from_str(line).expect("mc prints JSON lines"))
            .collect();
        let arn = format!("arn:aws:s3:::{}", self.name);
        let mut scoped = Vec::new();
        for user in users {
            let (Some(key), Some(policy)) =
                (user["accessKey"].as_str(), user["policyName"].as_str())
            else {
                continue;
            };
            if !policy.starts_with("organism-") {
                continue;
            }
            let output = mc(&["admin", "policy", "info", MC_ALIAS, policy, "--json"]);
            // Another test's daemon may remove its user's policy, such as
            // its startup check's, between the listing and now.
            if String::from_utf8_lossy(&output.stdout).contains("XMinioAdminNoSuchPolicy") {
                continue;
            }
            assert_success("mc admin policy info", &output);
            let info: serde_json::Value =
                serde_json::from_slice(&output.stdout).expect("mc prints JSON");
            let resources: Vec<String> = info["policyInfo"]["Policy"]["Statement"]
                .as_array()
                .into_iter()
                .flatten()
                .flat_map(|statement| {
                    statement["Resource"]
                        .as_array()
                        .cloned()
                        .unwrap_or_default()
                })
                .filter_map(|resource| resource.as_str().map(str::to_string))
                .collect();
            if resources
                .iter()
                .any(|resource| resource == &arn || resource.starts_with(&format!("{arn}/")))
            {
                scoped.push((key.to_string(), resources));
            }
        }
        scoped
    }

    /// What the key `access_key`/`secret_key`, such as one a Node holds,
    /// may do with the object `key`, or, for [`KeyAccess::List`], under the
    /// prefix `key/`: whether MinIO let it.
    pub fn allows(&self, access_key: &str, secret_key: &str, access: KeyAccess, key: &str) -> bool {
        let target = format!("{MC_ALIAS}/{}/{key}", self.name);
        let output = match access {
            KeyAccess::Write => mc_as(access_key, secret_key, &["pipe", &target], b"probe"),
            KeyAccess::Read => mc_as(access_key, secret_key, &["cat", &target], b""),
            KeyAccess::List => mc_as(access_key, secret_key, &["ls", &format!("{target}/")], b""),
            KeyAccess::Delete => mc_as(access_key, secret_key, &["rm", &target], b""),
        };
        output.status.success()
    }

    /// Writes `body` to `key`, as another writer to the bucket would.
    pub fn put(&self, key: &str, body: &str) {
        let output = mc_with_input(
            &["pipe", &format!("{MC_ALIAS}/{}/{key}", self.name)],
            body.as_bytes(),
        );
        assert_success("mc pipe", &output);
    }
}

impl Drop for TestBucket {
    fn drop(&mut self) {
        let output = mc(&["rb", "--force", &format!("{MC_ALIAS}/{}", self.name)]);
        if !output.status.success() && !thread::panicking() {
            assert_success("mc rb", &output);
        }
    }
}

/// Whether a bucket with this name exists in MinIO.
pub fn bucket_exists(name: &str) -> bool {
    mc(&["stat", &format!("{MC_ALIAS}/{name}")])
        .status
        .success()
}

/// Polls `check` until it returns `Some`, failing the test with `what` after
/// `timeout`.
pub fn wait_until<T>(what: &str, timeout: Duration, mut check: impl FnMut() -> Option<T>) -> T {
    let deadline = Instant::now() + timeout;
    loop {
        if let Some(value) = check() {
            return value;
        }
        assert!(Instant::now() < deadline, "timed out waiting for {what}");
        thread::sleep(Duration::from_millis(200));
    }
}

/// The kernel's Landlock ABI, when it has Landlock.
pub fn landlock_abi() -> Option<u32> {
    #[cfg(target_os = "linux")]
    {
        const LANDLOCK_CREATE_RULESET: libc::c_long = 444;
        const VERSION: libc::c_uint = 1;
        // SAFETY: with a null attribute, a size of 0 and the version flag the
        // call only reports the ABI.
        let abi = unsafe {
            libc::syscall(
                LANDLOCK_CREATE_RULESET,
                std::ptr::null::<libc::c_void>(),
                0usize,
                VERSION,
            )
        };
        u32::try_from(abi).ok()
    }
    #[cfg(not(target_os = "linux"))]
    None
}

/// The `sandbox.mode` test daemons run with: `ORGANISM_TEST_SANDBOX` when
/// set, else `landlock` on a kernel with Landlock ABI 9, else `none`.
pub fn sandbox_mode() -> String {
    if let Ok(mode) = std::env::var("ORGANISM_TEST_SANDBOX") {
        return mode;
    }
    match landlock_abi() {
        Some(abi) if abi >= 9 => "landlock".to_string(),
        _ => "none".to_string(),
    }
}

/// Where [`free_port`] and, without `ORGANISM_TEST_PORT_RANGE`,
/// [`free_blocks`] look: outside MinIO's and the kernel's ranges and
/// organismd's default `celld.portRange`.
const FREE_PORTS: (u16, u16) = (30000, 32699);

/// `ORGANISM_TEST_PORT_RANGE` (`<first>-<last>`), the loopback ports the
/// harness gives test Nodes, for a host whose firewall refuses organismd's
/// default `celld.portRange`; unset keeps today's choices.
fn test_port_range() -> Option<(u16, u16)> {
    static RANGE: std::sync::OnceLock<Option<(u16, u16)>> = std::sync::OnceLock::new();
    *RANGE.get_or_init(|| {
        let value = env::var("ORGANISM_TEST_PORT_RANGE").ok()?;
        let parsed = value
            .split_once('-')
            .and_then(|(first, last)| Some((first.trim().parse().ok()?, last.trim().parse().ok()?)))
            .filter(|(first, last): &(u16, u16)| {
                *first > 0 && last.checked_sub(*first).is_some_and(|span| span >= 15)
            });
        Some(parsed.unwrap_or_else(|| {
            panic!("ORGANISM_TEST_PORT_RANGE must be <first>-<last>, 16 ports or more: {value:?}")
        }))
    })
}

/// The two halves of `ORGANISM_TEST_PORT_RANGE`, each whole blocks: test
/// daemons' default `celld.portRange` and [`free_blocks`]'s, kept apart so
/// a default daemon never takes a block a narrow-range test just found free.
fn test_port_halves() -> Option<((u16, u16), (u16, u16))> {
    let (first, last) = test_port_range()?;
    let half = (last - first + 1) / 8 * 4;
    Some(((first, first + half - 1), (first + half, last)))
}

/// The `celld.portRange` a test daemon gets unless its config sets one:
/// the first half of `ORGANISM_TEST_PORT_RANGE`, else organismd's default.
pub fn daemon_port_range() -> Option<(u16, u16)> {
    test_port_halves().map(|(daemons, _)| daemons)
}

fn seed() -> u64 {
    u64::from(std::process::id())
        ^ u64::from(
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap()
                .subsec_nanos(),
        )
}

/// One free port in 30000-32699, outside MinIO's and the kernel's ranges and
/// every test Node's `celld.portRange`.
pub fn free_port() -> u16 {
    let (first, last) = FREE_PORTS;
    let count = u64::from(last - first + 1);
    let seed = seed();
    let taken = test_port_range();
    (0..count)
        .map(|step| first + ((seed + step) % count) as u16)
        .filter(|port| !taken.is_some_and(|(low, high)| (low..=high).contains(port)))
        .find(|port| std::net::TcpListener::bind(("127.0.0.1", *port)).is_ok())
        .expect("a free port in 30000-32699 outside ORGANISM_TEST_PORT_RANGE")
}

/// The first of `blocks` whole blocks of free ports, an App's four each, for
/// a `celld.portRange` of exactly that many: in the second half of
/// `ORGANISM_TEST_PORT_RANGE` when it is set, else in 30000-32699.
pub fn free_blocks(blocks: u16) -> u16 {
    let (first, last) = test_port_halves().map_or(FREE_PORTS, |(_, blocks)| blocks);
    let ports = 4 * blocks;
    let starts = u64::from(last - first + 1) / u64::from(ports);
    let seed = seed();
    (0..starts)
        .map(|step| first + ((seed + step) % starts) as u16 * ports)
        .find(|first| {
            (0..ports)
                .all(|offset| std::net::TcpListener::bind(("127.0.0.1", first + offset)).is_ok())
        })
        .unwrap_or_else(|| panic!("{blocks} free port blocks in {first}-{last}"))
}

/// celld's output without the timestamped warnings its allocator logs on
/// macOS, where jemalloc can't run a background thread.
pub fn without_allocator_warning(output: &[u8]) -> String {
    String::from_utf8_lossy(output)
        .lines()
        .filter(|line| !line.starts_with("<jemalloc>:") && !line.contains(" celld::memory: "))
        .map(|line| format!("{line}\n"))
        .collect()
}

fn require_env(key: &str) -> String {
    env::var(key).unwrap_or_else(|_| {
        panic!("{key} is unset; run the integration tests through `devenv test`")
    })
}

fn wait_for_minio() {
    let deadline = Instant::now() + READY_TIMEOUT;
    loop {
        let output = mc(&["ready", MC_ALIAS]);
        if output.status.success() {
            return;
        }
        if Instant::now() >= deadline {
            assert_success("MinIO did not become ready: mc ready", &output);
        }
        thread::sleep(Duration::from_millis(250));
    }
}

fn unique_bucket_name() -> String {
    static COUNTER: AtomicU32 = AtomicU32::new(0);
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .expect("clock is before the Unix epoch")
        .as_nanos();
    format!(
        "organism-test-{}-{}-{nanos}",
        std::process::id(),
        COUNTER.fetch_add(1, Ordering::Relaxed),
    )
}

/// Runs `mc` with a configuration no other invocation shares. devenv's `mc`
/// wrapper rewrites `config.json` in `MINIO_CLIENT_CONFIG_DIR` on every call, so
/// parallel tests sharing that directory read each other's half-written files.
/// Each call gets a fresh directory, and `MC_HOST_<alias>` points the alias at
/// this checkout's MinIO without reading any config file.
fn mc(args: &[&str]) -> Output {
    mc_with_input(args, &[])
}

/// Runs `mc` like [`mc`], writing `input` to its stdin.
fn mc_with_input(args: &[&str], input: &[u8]) -> Output {
    let (user, password) = (
        require_env("MINIO_ROOT_USER"),
        require_env("MINIO_ROOT_PASSWORD"),
    );
    mc_as(&user, &password, args, input)
}

/// Runs `mc` like [`mc_with_input`], with its `local` alias holding the
/// key `access_key`/`secret_key` instead of MinIO's root credentials.
fn mc_as(access_key: &str, secret_key: &str, args: &[&str], input: &[u8]) -> Output {
    let config_dir = tempfile::tempdir().expect("failed to create an mc config directory");
    let host = format!(
        "http://{access_key}:{secret_key}@127.0.0.1:{}",
        require_env("MINIO_PORT"),
    );
    let mut child = Command::new("mc")
        .args(args)
        .env("MINIO_CLIENT_CONFIG_DIR", config_dir.path())
        .env(format!("MC_HOST_{MC_ALIAS}"), host)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("failed to run mc; run the integration tests through `devenv test`");
    child
        .stdin
        .take()
        .unwrap()
        .write_all(input)
        .expect("write to mc stdin");
    child.wait_with_output().expect("wait for mc")
}

/// A MinIO user a test created, removed when dropped.
pub struct MinioUser {
    pub access_key: String,
    pub secret_key: String,
}

impl Drop for MinioUser {
    fn drop(&mut self) {
        let _ = mc(&["admin", "user", "remove", MC_ALIAS, &self.access_key]);
    }
}

fn assert_success(what: &str, output: &Output) {
    assert!(
        output.status.success(),
        "{what} failed ({}):\nstdout: {}\nstderr: {}",
        output.status,
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr),
    );
}
