//! Integration harness shared by organismd API tests.
//!
//! Tests run inside `devenv test` (or `devenv shell` with `devenv up`), which
//! provides pinned legacy celld fixtures and disposable SeaweedFS. The Linux
//! workerd launcher smoke fixture is in `src/workerd/launcher.rs` and is run
//! explicitly by the rust-1 CI shard.

// Each integration test binary compiles this module separately and uses only
// part of it.
#![allow(dead_code)]

mod celld;
mod daemon;
mod ndjson;
mod process;
mod proxy;
mod public;
mod store;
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
use std::process::Command;
use std::sync::atomic::{AtomicU32, Ordering};
use std::thread;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

/// The celld version organismd is pinned to.
pub const CELLD_VERSION: &str = "0.6.3";

const READY_TIMEOUT: Duration = Duration::from_secs(30);

/// Connection details for the devenv SeaweedFS S3 service.
#[derive(Clone, Debug)]
pub struct TestStore {
    pub endpoint: String,
    pub access_key: String,
    pub secret_key: String,
    pub region: String,
}

pub struct Harness {
    pub store: TestStore,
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

    /// Connects to the devenv SeaweedFS S3 service and waits until it serves requests.
    pub fn start() -> Self {
        let started = Instant::now();
        let store = TestStore {
            endpoint: require_env("ORGANISM_TEST_S3_ENDPOINT"),
            access_key: require_env("ORGANISM_TEST_S3_ACCESS_KEY_ID"),
            secret_key: require_env("ORGANISM_TEST_S3_SECRET_ACCESS_KEY"),
            region: require_env("ORGANISM_TEST_S3_REGION"),
        };
        wait_for_seaweedfs(&store.endpoint);
        Self {
            store,
            name: thread::current().name().unwrap_or_default().to_string(),
            started,
        }
    }

    /// Creates a bucket no other test shares. It is deleted, with its contents,
    /// when the returned value drops.
    pub fn bucket(&self) -> TestBucket {
        let name = unique_bucket_name();
        store::create_bucket(&name);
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
    /// Whether the bucket currently exists in SeaweedFS.
    pub fn exists(&self) -> bool {
        bucket_exists(&self.name)
    }

    /// Every object key under `prefix/`, relative to the bucket.
    pub fn keys(&self, prefix: &str) -> Vec<String> {
        store::list(self, Some(prefix))
    }

    /// Every object key in the bucket.
    pub fn all_keys(&self) -> Vec<String> {
        store::list(self, None)
    }

    /// The object at `key`, if there is one.
    pub fn get(&self, key: &str) -> Option<String> {
        store::get(self, key)
    }

    /// Copies a directory of test objects into a Prefix in one S3 API operations.
    pub fn mirror(&self, directory: &Path, prefix: &str) {
        fn copy(bucket: &TestBucket, directory: &Path, root: &Path, prefix: &str) {
            for entry in std::fs::read_dir(directory).expect("read artifact directory") {
                let path = entry.expect("read artifact entry").path();
                if path.is_dir() {
                    copy(bucket, &path, root, prefix);
                    continue;
                }
                let relative = path.strip_prefix(root).expect("artifact is under its root");
                let key = format!("{prefix}/{}", relative.to_string_lossy());
                store::put_bytes(bucket, &key, &std::fs::read(path).expect("read artifact"));
            }
        }
        copy(self, directory, directory, prefix);
    }

    /// A static SeaweedFS identity allowed to access objects but not administer IAM.
    pub fn user_without_admin(&self) -> TestUser {
        TestUser {
            access_key: require_env("ORGANISM_TEST_S3_OBJECT_ACCESS_KEY_ID"),
            secret_key: require_env("ORGANISM_TEST_S3_OBJECT_SECRET_ACCESS_KEY"),
        }
    }

    /// What the key `access_key`/`secret_key` may do with object `key` (or
    /// under prefix `key/` for listing), observed through the S3 API.
    pub fn allows(&self, access_key: &str, secret_key: &str, access: KeyAccess, key: &str) -> bool {
        store::allows(self, access_key, secret_key, access, key)
    }

    /// Writes `body` to `key`, as another writer to the bucket would.
    pub fn put(&self, key: &str, body: &str) {
        store::put(self, key, body);
    }
}

impl Drop for TestBucket {
    fn drop(&mut self) {
        if !thread::panicking() {
            store::delete_bucket(&self.name);
        }
    }
}

/// Whether a bucket with this name exists in SeaweedFS.
pub fn bucket_exists(name: &str) -> bool {
    store::bucket_exists(name)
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
/// [`free_blocks`] look: outside SeaweedFS's and the kernel's ranges and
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

/// One free port in 30000-32699, outside SeaweedFS's and the kernel's ranges and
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

fn wait_for_seaweedfs(endpoint: &str) {
    let deadline = Instant::now() + READY_TIMEOUT;
    loop {
        let address = endpoint
            .strip_prefix("http://")
            .expect("test endpoint uses HTTP");
        if std::net::TcpStream::connect(address).is_ok() {
            return;
        }
        assert!(
            Instant::now() < deadline,
            "SeaweedFS did not become ready at {endpoint} within {READY_TIMEOUT:?}"
        );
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

/// A static test S3 identity used to check refusals from a non-admin key.
pub struct TestUser {
    pub access_key: String,
    pub secret_key: String,
}
