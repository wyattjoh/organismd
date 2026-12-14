//! Confining each workerd Instance child to what it needs, with Linux Landlock.
//!
//! An Instance keeps organismd's uid, so its Landlock domain is all that keeps a
//! compromised Worker from organismd's state (other Apps' data directories,
//! tailscaled's state, the API socket) and from other Apps' Instance ports and
//! the TCP API port. The ruleset handles every filesystem right, TCP bind
//! and connect, and the signal and abstract UNIX socket scopes, and allows
//! only what [`Sandbox`] grants: connecting to any port but `portRange`
//! and the API's, binding its own slot's ports and connecting to the other
//! slot's operator port, its data directory, workerd and the libraries and
//! host files it reads.
//!
//! What to allow is planned by pure functions ([`connect_ports`],
//! `Supervisor`'s instance ports, [`path_plan`]); only [`Sandbox::prepare`] and
//! [`BaseRuleset::for_workerd`] make syscalls, which fail with
//! [`std::io::ErrorKind::Unsupported`] off Linux.

pub mod landlock;

use std::ffi::OsString;
use std::fs::{File, OpenOptions};
use std::io;
use std::os::fd::AsFd as _;
use std::os::unix::fs::OpenOptionsExt as _;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use anyhow::{Context, bail};
use serde::Serialize;

use crate::config::{PortRange, SandboxMode};
use landlock::{
    ACCESS_FS_EXECUTE, ACCESS_FS_IOCTL_DEV, ACCESS_FS_MAKE_BLOCK, ACCESS_FS_MAKE_CHAR,
    ACCESS_FS_READ_DIR, ACCESS_FS_READ_FILE, ACCESS_FS_RESOLVE_UNIX, ACCESS_FS_TRUNCATE,
    ACCESS_FS_WRITE_FILE, ACCESS_NET_BIND_TCP, ACCESS_NET_CONNECT_TCP, Ruleset, RulesetAttr,
    SCOPE_ABSTRACT_UNIX_SOCKET, SCOPE_SIGNAL,
};

/// The oldest Landlock ABI that handles everything [`HANDLED`] names
/// (`ACCESS_FS_RESOLVE_UNIX` came in ABI 9).
pub const MIN_ABI: u32 = 9;

/// Every `ACCESS_FS_*` right, bits 0 to 16.
const ACCESS_FS_ALL: u64 = (1 << 17) - 1;

/// What an Instance's ruleset handles: everything in it is denied unless a rule
/// allows it.
pub const HANDLED: RulesetAttr = RulesetAttr {
    handled_access_fs: ACCESS_FS_ALL,
    handled_access_net: ACCESS_NET_BIND_TCP | ACCESS_NET_CONNECT_TCP,
    scoped: SCOPE_SIGNAL | SCOPE_ABSTRACT_UNIX_SOCKET,
};

/// Reading files and listing directories.
pub const READ: u64 = ACCESS_FS_READ_FILE | ACCESS_FS_READ_DIR;
/// Reading and executing, for programs and their libraries.
pub const READ_EXEC: u64 = READ | ACCESS_FS_EXECUTE;
/// An Instance's own data directory: everything but executing what it writes
/// there, making devices, and device `ioctl`s.
pub const INSTANCE_DIR: u64 = ACCESS_FS_ALL
    & !(ACCESS_FS_EXECUTE | ACCESS_FS_MAKE_CHAR | ACCESS_FS_MAKE_BLOCK | ACCESS_FS_IOCTL_DEV);

/// The rights the kernel accepts in a rule on a file rather than a
/// directory; a grant on a file keeps only these.
const FILE_ACCESS: u64 = ACCESS_FS_EXECUTE
    | ACCESS_FS_WRITE_FILE
    | ACCESS_FS_READ_FILE
    | ACCESS_FS_TRUNCATE
    | ACCESS_FS_IOCTL_DEV
    | ACCESS_FS_RESOLVE_UNIX;

/// Where the system's programs and libraries live.
const LIBRARIES: &[&str] = &["/nix/store", "/usr", "/lib", "/lib64", "/bin"];

/// Host files under `/etc` that name resolution and TLS read.
const ETC_READ: &[&str] = &[
    "/etc/resolv.conf",
    "/etc/hosts",
    "/etc/nsswitch.conf",
    "/etc/gai.conf",
    "/etc/host.conf",
    "/etc/services",
    "/etc/protocols",
    "/etc/localtime",
    "/etc/ssl",
    "/etc/pki",
    "/etc/ca-certificates",
];

/// The TLS certificate locations among [`crate::workerd::INHERITED_ENV`].
const TLS_ENV: &[&str] = &["SSL_CERT_FILE", "SSL_CERT_DIR", "NIX_SSL_CERT_FILE"];

/// What workerd, its allocator and V8 read about the machine. workerd finds its
/// cgroup's limits through `/proc/self`, which the child allows itself.
const HOST_READ: &[&str] = &[
    "/proc/meminfo",
    "/proc/stat",
    "/proc/cpuinfo",
    "/proc/sys/vm/overcommit_memory",
    "/sys/fs/cgroup",
    "/sys/devices/system/cpu",
    // jemalloc's transparent huge page setting.
    "/sys/kernel/mm/transparent_hugepage",
    "/dev/urandom",
    "/dev/random",
    "/dev/zero",
];

/// The resolver daemons' sockets glibc's lookups connect to.
const RESOLVER_SOCKETS: &[&str] = &[
    "/var/run/nscd/socket",
    "/run/nscd/socket",
    "/run/systemd/resolve/io.systemd.Resolve",
];

/// How every Instance is confined, as status reports it.
#[derive(Clone, Copy, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct SandboxView {
    pub mode: SandboxMode,
    /// The kernel's Landlock ABI, under `landlock`.
    pub abi: Option<u32>,
}

/// What the sandbox is built from, all fixed for the daemon's life.
#[derive(Debug, Clone)]
pub struct Settings {
    /// `portRange`: every Instance's ports, denied to all but their own.
    pub port_range: PortRange,
    /// The TCP API's port, when `api.listen` is set.
    pub api_port: Option<u16>,
    /// The bucket endpoint's port when the endpoint is on loopback; allowed
    /// even inside the denied ports.
    pub s3_port: Option<u16>,
    /// workerd's absolute path; symlinks are resolved.
    pub workerd: PathBuf,
    /// organismd's `dataDir`, which no base grant may hold.
    pub data_dir: PathBuf,
    /// `sandbox.readPaths`: more paths every Instance may read.
    pub read_paths: Vec<PathBuf>,
    /// `sandbox.apiApps`: the Apps whose Instances may connect to the TCP API.
    pub api_apps: Vec<String>,
}

/// One path a ruleset allows, and the `ACCESS_FS_*` rights it allows there.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Grant {
    pub path: PathBuf,
    pub access: u64,
}

impl Grant {
    fn new(path: impl Into<PathBuf>, access: u64) -> Self {
        Self {
            path: path.into(),
            access,
        }
    }
}

/// The Instances' sandbox: what every Instance's ruleset allows, planned once at
/// startup. Cloning it is cheap.
#[derive(Debug, Clone)]
pub struct Sandbox(Arc<Plan>);

#[derive(Debug)]
struct Plan {
    port_range: PortRange,
    /// The ports every Instance may connect to, about 55,000 of them.
    connect: Vec<u16>,
    /// The paths every Instance may reach, symlinks not yet resolved.
    paths: Vec<Grant>,
    /// `dataDir`, resolved.
    data_dir: PathBuf,
    /// The TCP API's port, which only `api_apps`' Instances may connect to.
    api_port: Option<u16>,
    api_apps: Vec<String>,
}

impl Sandbox {
    /// Plans the sandbox, refusing a base grant that holds `dataDir` (or
    /// lies in it), which would open every App's data to every Instance. This
    /// is the preflight; it makes no Landlock syscall.
    pub fn new(settings: Settings) -> anyhow::Result<Self> {
        let connect = connect_ports(settings.port_range, settings.api_port, settings.s3_port)?;
        let workerd = settings.workerd.canonicalize().with_context(|| {
            format!(
                "sandbox: resolving workerd at {}",
                settings.workerd.display()
            )
        })?;
        let data_dir = settings.data_dir.canonicalize().with_context(|| {
            format!("sandbox: resolving dataDir {}", settings.data_dir.display())
        })?;
        let paths = path_plan(&workerd, &settings.read_paths, |key| std::env::var_os(key));
        check_data_dir(&data_dir, &resolve(&paths)?)?;
        Ok(Self(Arc::new(Plan {
            port_range: settings.port_range,
            connect,
            paths,
            data_dir,
            api_port: settings.api_port,
            api_apps: settings.api_apps,
        })))
    }

    /// Refuses a grant that would let every Instance read `path`, a credential
    /// of organismd's such as the secrets identity, which `what` names.
    pub fn check_private(&self, what: &str, path: &Path) -> anyhow::Result<()> {
        let Ok(path) = path.canonicalize() else {
            return Ok(());
        };
        let grants = resolve(&self.0.paths)?;
        let Some(grant) = grants.iter().find(|grant| path.starts_with(&grant.path)) else {
            return Ok(());
        };
        bail!(
            "sandbox: every Instance may read {}, which holds {what} ({}); move it or drop the path from sandbox.readPaths",
            grant.path.display(),
            path.display()
        )
    }

    /// A fresh ruleset with every Instance's rules, built off the runtime's
    /// threads since it takes tens of thousands of syscalls (about 25 ms).
    /// Symlinks are resolved anew each time, so a resolver configuration
    /// that moved is followed.
    pub async fn prepare(&self) -> anyhow::Result<BaseRuleset> {
        let plan = self.0.clone();
        tokio::task::spawn_blocking(move || Plan::build(&plan))
            .await
            .context("sandbox: building the ruleset")?
    }
}

impl Plan {
    fn build(self: &Arc<Self>) -> anyhow::Result<BaseRuleset> {
        let ruleset = Ruleset::create(&HANDLED).context("sandbox: creating a Landlock ruleset")?;
        for &port in &self.connect {
            ruleset
                .add_net_port(port, ACCESS_NET_CONNECT_TCP)
                .with_context(|| format!("sandbox: allowing port {port}"))?;
        }
        let grants = resolve(&self.paths)?;
        check_data_dir(&self.data_dir, &grants)?;
        for grant in &grants {
            allow(&ruleset, grant)?;
        }
        Ok(BaseRuleset {
            ruleset,
            plan: self.clone(),
        })
    }
}

/// A ruleset with every Instance's rules but none of one Instance's own, from
/// [`Sandbox::prepare`]. [`BaseRuleset::for_workerd`] consumes it, since rules
/// only accumulate: one Instance's ruleset must never reach another.
#[derive(Debug)]
pub struct BaseRuleset {
    ruleset: Ruleset,
    plan: Arc<Plan>,
}

impl BaseRuleset {
    /// Adds the rules of a workerd Instance with data directory `instance_dir`
    /// and cluster port `cluster`: its directory, binding that cluster port
    /// and connecting to the other slot's cluster port. An App with a private
    /// API binding may also connect to the authenticated API's bound port.
    /// The child still adds
    /// `/proc/self` and restricts itself.
    #[allow(
        dead_code,
        reason = "the launcher is consumed by INFRA-445 and production wiring belongs to INFRA-446"
    )]
    pub fn for_workerd(
        self,
        program: &Path,
        instance_dir: &Path,
        cluster: u16,
        api_app: Option<&str>,
    ) -> anyhow::Result<Ruleset> {
        let program = program
            .canonicalize()
            .context("sandbox: resolving workerd")?;
        let executable = Grant::new(program, READ_EXEC);
        check_data_dir(&self.plan.data_dir, std::slice::from_ref(&executable))?;
        allow(&self.ruleset, &executable)?;
        let (bind, peer) = workerd_cluster_ports(self.plan.port_range, cluster)?;
        let tmp = instance_dir.join("tmp");
        std::fs::create_dir_all(&tmp)
            .with_context(|| format!("sandbox: creating {}", tmp.display()))?;
        allow(&self.ruleset, &Grant::new(instance_dir, INSTANCE_DIR))?;
        self.ruleset
            .add_net_port(bind, ACCESS_NET_BIND_TCP)
            .with_context(|| format!("sandbox: allowing cluster bind port {bind}"))?;
        self.ruleset
            .add_net_port(peer, ACCESS_NET_CONNECT_TCP)
            .with_context(|| format!("sandbox: allowing peer cluster connect port {peer}"))?;
        if let Some(app) = api_app {
            self.allow_api_port(app)?;
        }
        Ok(self.ruleset)
    }

    fn allow_api_port(&self, app: &str) -> anyhow::Result<()> {
        if let Some(port) = self.plan.api_port
            && self.plan.api_apps.iter().any(|name| name == app)
        {
            self.ruleset
                .add_net_port(port, ACCESS_NET_CONNECT_TCP)
                .with_context(|| format!("sandbox: allowing API connect port {port}"))?;
        }
        Ok(())
    }
}

/// The workerd cluster TCP bind and peer-connect ports for a slot, in a
/// four-port App block. Slot A listens at block+1 and peers with block+3;
/// slot B listens at block+3 and peers with block+1.
#[allow(
    dead_code,
    reason = "the launcher is consumed by INFRA-445 and production wiring belongs to INFRA-446"
)]
pub fn workerd_cluster_ports(range: PortRange, cluster: u16) -> anyhow::Result<(u16, u16)> {
    let block = range.block_of(cluster).ok_or_else(|| {
        anyhow::anyhow!("sandbox: {cluster} is not a cluster port in portRange ({range})")
    })?;
    if cluster == block + 1 {
        Ok((cluster, block + 3))
    } else if cluster == block + 3 {
        Ok((cluster, block + 1))
    } else {
        bail!("sandbox: {cluster} is not a slot's second port in portRange ({range})")
    }
}

/// Allows `grant` in `ruleset` through an `O_PATH` descriptor of its path,
/// which must already be resolved; one that vanished since is skipped.
fn allow(ruleset: &Ruleset, grant: &Grant) -> anyhow::Result<()> {
    let file = match open_path(&grant.path) {
        Ok(file) => file,
        Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(()),
        Err(err) => {
            return Err(err).with_context(|| format!("sandbox: opening {}", grant.path.display()));
        }
    };
    let is_dir = file
        .metadata()
        .with_context(|| format!("sandbox: inspecting {}", grant.path.display()))?
        .is_dir();
    let access = if is_dir {
        grant.access
    } else {
        grant.access & FILE_ACCESS
    };
    ruleset
        .add_path_beneath(file.as_fd(), access)
        .with_context(|| format!("sandbox: allowing {}", grant.path.display()))
}

/// `path` opened only to name it (`O_PATH`, close-on-exec).
fn open_path(path: &Path) -> io::Result<File> {
    #[cfg(target_os = "linux")]
    const O_PATH: i32 = libc::O_PATH;
    // Unreached: creating a ruleset fails first.
    #[cfg(not(target_os = "linux"))]
    const O_PATH: i32 = 0;
    OpenOptions::new()
        .read(true)
        .custom_flags(O_PATH)
        .open(path)
}

/// The ports an Instance may connect to whatever its block: every TCP port but
/// `range` and `api` (the denied ports), plus `s3`, the bucket endpoint's
/// loopback port, even when it is among them.
pub fn connect_ports(
    range: PortRange,
    api: Option<u16>,
    s3: Option<u16>,
) -> anyhow::Result<Vec<u16>> {
    let denied = |port: u16| range.contains(port) || api == Some(port);
    Ok((1..=u16::MAX)
        .filter(|&port| !denied(port) || s3 == Some(port))
        .collect())
}

/// The paths every Instance may reach, before symlinks are resolved: workerd
/// (whose path must be resolved) and its libraries, host files for name
/// resolution and TLS (with the certificates `env` names), what workerd reads
/// about the machine, the resolver sockets, and `read_paths`.
pub fn path_plan(
    program: &Path,
    read_paths: &[PathBuf],
    env: impl Fn(&str) -> Option<OsString>,
) -> Vec<Grant> {
    let mut plan = vec![Grant::new(program, READ_EXEC)];
    // The system's programs and libraries, which every user reads anyway:
    // a Nix-built workerd links against the store, another workerd (or a
    // wrapper script that execs one) against the rest. Missing ones are
    // skipped.
    plan.extend(LIBRARIES.iter().map(|path| Grant::new(path, READ_EXEC)));
    plan.extend(ETC_READ.iter().map(|path| Grant::new(path, READ)));
    plan.extend(
        TLS_ENV
            .iter()
            .filter_map(|key| env(key))
            .map(|path| Grant::new(path, READ)),
    );
    plan.extend(HOST_READ.iter().map(|path| Grant::new(path, READ)));
    plan.push(Grant::new(
        "/dev/null",
        ACCESS_FS_READ_FILE | ACCESS_FS_WRITE_FILE,
    ));
    plan.extend(
        RESOLVER_SOCKETS
            .iter()
            .map(|path| Grant::new(path, ACCESS_FS_RESOLVE_UNIX)),
    );
    plan.extend(read_paths.iter().map(|path| Grant::new(path, READ)));
    plan
}

/// `plan` with every path resolved through its symlinks, skipping the
/// paths that don't exist.
pub fn resolve(plan: &[Grant]) -> anyhow::Result<Vec<Grant>> {
    let mut grants = Vec::with_capacity(plan.len());
    for grant in plan {
        match grant.path.canonicalize() {
            Ok(path) => grants.push(Grant::new(path, grant.access)),
            Err(err) if err.kind() == io::ErrorKind::NotFound => {}
            Err(err) => {
                return Err(err)
                    .with_context(|| format!("sandbox: resolving {}", grant.path.display()));
            }
        }
    }
    Ok(grants)
}

/// Refuses `grants` (resolved) when one holds `data_dir` (resolved) or
/// lies in it: Instances reach only their own data directory there.
pub fn check_data_dir(data_dir: &Path, grants: &[Grant]) -> anyhow::Result<()> {
    let Some(grant) = grants
        .iter()
        .find(|grant| data_dir.starts_with(&grant.path) || grant.path.starts_with(data_dir))
    else {
        return Ok(());
    };
    bail!(
        "sandbox: every Instance may reach {}, which overlaps dataDir ({}) and would expose every App's data; move dataDir or drop the path from sandbox.readPaths",
        grant.path.display(),
        data_dir.display()
    )
}

/// The running kernel's Landlock ABI, refused unless it handles everything
/// an Instance's ruleset does ([`MIN_ABI`]).
pub fn check_abi() -> anyhow::Result<u32> {
    let advice = "set sandbox.mode to \"none\" to run Instances unconfined";
    let abi = landlock::abi().map_err(|error| match landlock::unavailable(&error) {
        Some(landlock::Unavailable::NotLinux) => {
            anyhow::anyhow!("sandbox: Landlock needs Linux, and this host isn't; {advice}")
        }
        Some(landlock::Unavailable::NotBuilt) => anyhow::anyhow!(
            "sandbox: this kernel was built without Landlock (ENOSYS); use Linux 7.1 or newer with CONFIG_SECURITY_LANDLOCK, or {advice}"
        ),
        Some(landlock::Unavailable::Disabled) => anyhow::anyhow!(
            "sandbox: Landlock is built but not enabled (EOPNOTSUPP); add landlock to the kernel's lsm= boot parameter, or {advice}"
        ),
        None => anyhow::Error::new(error).context("sandbox: probing Landlock"),
    })?;
    if abi < MIN_ABI {
        bail!(
            "sandbox: this kernel has Landlock ABI {abi}, but Instances need ABI {MIN_ABI} (Linux 7.1) or newer; upgrade the kernel, or {advice}"
        );
    }
    Ok(abi)
}

/// Refuses a `range` that overlaps the kernel's ephemeral ports, which an
/// outgoing connection's source port could take from an Instance; a host without
/// the setting (not Linux) passes.
pub fn check_ephemeral(range: PortRange) -> anyhow::Result<()> {
    const SETTING: &str = "/proc/sys/net/ipv4/ip_local_port_range";
    let Ok(text) = std::fs::read_to_string(SETTING) else {
        return Ok(());
    };
    let mut bounds = text.split_whitespace().map(str::parse::<u16>);
    let (Some(Ok(first)), Some(Ok(last))) = (bounds.next(), bounds.next()) else {
        bail!("sandbox: read {SETTING}: expected two ports, got {text:?}");
    };
    if range.first <= last && first <= range.last {
        bail!(
            "portRange {range} overlaps the kernel's ephemeral ports {first}-{last} (net.ipv4.ip_local_port_range); move the range below {first}"
        );
    }
    Ok(())
}

/// What a forked Instance child runs before it execs: allows itself its own
/// `/proc/self`, sets `PR_SET_NO_NEW_PRIVS` and enforces `ruleset`, logging
/// denials after the exec. It makes only syscalls and allocates nothing, so
/// it is fit for `pre_exec`; the ruleset's descriptor closes on exec.
pub fn confinement(ruleset: Ruleset) -> impl FnMut() -> io::Result<()> + Send + Sync + 'static {
    move || {
        #[cfg(target_os = "linux")]
        // SAFETY: open and close take a valid C string and a descriptor
        // this closure owns.
        unsafe {
            let fd = libc::open(c"/proc/self".as_ptr(), libc::O_PATH | libc::O_CLOEXEC);
            if fd < 0 {
                return Err(io::Error::last_os_error());
            }
            let added = ruleset.add_path_beneath(std::os::fd::BorrowedFd::borrow_raw(fd), READ);
            libc::close(fd);
            added?;
            if libc::prctl(libc::PR_SET_NO_NEW_PRIVS, 1, 0, 0, 0) != 0 {
                return Err(io::Error::last_os_error());
            }
        }
        landlock::restrict_self(
            std::os::fd::AsRawFd::as_raw_fd(&ruleset),
            landlock::RESTRICT_SELF_LOG_NEW_EXEC_ON,
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const RANGE: PortRange = PortRange {
        first: 20000,
        last: 20009,
    };

    #[test]
    fn nodes_connect_anywhere_but_the_port_range_and_the_api() {
        let ports = connect_ports(RANGE, Some(7000), None).unwrap();
        assert_eq!(ports.len(), 65535 - 10 - 1);
        assert_eq!(ports.first(), Some(&1));
        assert_eq!(ports.last(), Some(&u16::MAX));
        for denied in [7000, 20000, 20005, 20009] {
            assert!(!ports.contains(&denied), "{denied}");
        }
        for allowed in [443, 6999, 7001, 19999, 20010] {
            assert!(ports.contains(&allowed), "{allowed}");
        }
        assert!(ports.is_sorted());

        let without_api = connect_ports(RANGE, None, None).unwrap();
        assert!(without_api.contains(&7000));
    }

    #[test]
    fn a_loopback_s3_endpoint_is_reachable_even_among_the_denied_ports() {
        let ports = connect_ports(RANGE, Some(7000), Some(20003)).unwrap();
        assert!(ports.contains(&20003));
        assert!(!ports.contains(&20002));
        assert!(ports.is_sorted());

        let ports = connect_ports(RANGE, Some(9000), Some(9000)).unwrap();
        assert!(ports.contains(&9000));
    }

    #[test]
    fn workerd_binds_its_slot_cluster_port_and_connects_to_peer_cluster_port() {
        assert_eq!(workerd_cluster_ports(RANGE, 20001).unwrap(), (20001, 20003));
        assert_eq!(workerd_cluster_ports(RANGE, 20003).unwrap(), (20003, 20001));
        assert_eq!(workerd_cluster_ports(RANGE, 20005).unwrap(), (20005, 20007));
        assert!(workerd_cluster_ports(RANGE, 20000).is_err());
        assert!(workerd_cluster_ports(RANGE, 20008).is_err());
    }

    fn paths(plan: &[Grant]) -> Vec<&Path> {
        plan.iter().map(|grant| grant.path.as_path()).collect()
    }

    #[test]
    fn workerd_runs_with_the_systems_programs_and_libraries() {
        let plan = path_plan(Path::new("/opt/workerd/bin/workerd"), &[], |_| None);
        assert_eq!(plan[0], Grant::new("/opt/workerd/bin/workerd", READ_EXEC));
        for path in ["/nix/store", "/usr", "/lib", "/lib64", "/bin"] {
            assert!(plan.contains(&Grant::new(path, READ_EXEC)), "{path}");
        }
        assert!(!paths(&plan).contains(&Path::new("/opt")));
    }

    #[test]
    fn the_plan_reads_host_files_tls_paths_and_read_paths() {
        let plan = path_plan(
            Path::new("/usr/bin/workerd"),
            &[PathBuf::from("/srv/shared")],
            |key| (key == "SSL_CERT_FILE").then(|| "/opt/certs.pem".into()),
        );
        for path in [
            "/etc/resolv.conf",
            "/etc/ssl",
            "/opt/certs.pem",
            "/srv/shared",
        ] {
            assert!(plan.contains(&Grant::new(path, READ)), "{path}");
        }
        assert!(plan.contains(&Grant::new("/proc/meminfo", READ)));
        assert!(plan.contains(&Grant::new("/run/nscd/socket", ACCESS_FS_RESOLVE_UNIX)));
        assert!(plan.contains(&Grant::new(
            "/dev/null",
            ACCESS_FS_READ_FILE | ACCESS_FS_WRITE_FILE
        )));
        // Nothing but workerd and its libraries executes.
        let executable: Vec<_> = plan
            .iter()
            .filter(|grant| grant.access & ACCESS_FS_EXECUTE != 0)
            .collect();
        assert_eq!(executable.len(), 1 + LIBRARIES.len());
    }

    #[test]
    fn an_instance_dir_is_writable_but_not_executable() {
        assert_eq!(INSTANCE_DIR & ACCESS_FS_EXECUTE, 0);
        assert_eq!(
            INSTANCE_DIR & (ACCESS_FS_MAKE_CHAR | ACCESS_FS_MAKE_BLOCK),
            0
        );
        assert_eq!(INSTANCE_DIR & ACCESS_FS_IOCTL_DEV, 0);
        assert_ne!(INSTANCE_DIR & ACCESS_FS_WRITE_FILE, 0);
        assert_ne!(INSTANCE_DIR & ACCESS_FS_RESOLVE_UNIX, 0);
    }

    #[test]
    fn resolving_follows_symlinks_and_skips_missing_paths() {
        let dir = tempfile::TempDir::new().unwrap();
        let root = dir.path().canonicalize().unwrap();
        let target = root.join("resolv.conf");
        std::fs::write(&target, "").unwrap();
        let link = root.join("link");
        std::os::unix::fs::symlink(&target, &link).unwrap();

        let grants = resolve(&[
            Grant::new(&link, READ),
            Grant::new(root.join("missing"), READ),
            Grant::new(&root, READ_EXEC),
        ])
        .unwrap();
        assert_eq!(
            grants,
            [Grant::new(&target, READ), Grant::new(&root, READ_EXEC)]
        );
    }

    #[test]
    fn no_grant_may_overlap_the_data_dir() {
        let data_dir = Path::new("/usr/local/organism");
        let grant = |path: &str| [Grant::new(path, READ)];
        assert!(check_data_dir(data_dir, &grant("/usr")).is_err());
        assert!(check_data_dir(data_dir, &grant("/usr/local/organism")).is_err());
        assert!(check_data_dir(data_dir, &grant("/usr/local/organism/apps/a")).is_err());
        assert!(check_data_dir(data_dir, &grant("/usr/local/organism-other")).is_ok());
        assert!(check_data_dir(data_dir, &grant("/etc")).is_ok());
    }

    #[test]
    fn a_sandbox_refuses_a_read_path_holding_the_data_dir() {
        let dir = tempfile::TempDir::new().unwrap();
        let data_dir = dir.path().join("data");
        std::fs::create_dir(&data_dir).unwrap();
        let workerd = dir.path().join("workerd");
        std::fs::write(&workerd, "").unwrap();
        let settings = |read_paths| Settings {
            port_range: RANGE,
            api_port: None,

            s3_port: None,
            workerd: workerd.clone(),
            data_dir: data_dir.clone(),
            read_paths,
            api_apps: vec![],
        };
        Sandbox::new(settings(vec![])).unwrap();
        let err = Sandbox::new(settings(vec![dir.path().to_path_buf()])).unwrap_err();
        assert!(err.to_string().contains("overlaps dataDir"), "{err}");
    }

    #[cfg(not(target_os = "linux"))]
    #[tokio::test]
    async fn preparing_is_unsupported_off_linux() {
        let dir = tempfile::TempDir::new().unwrap();
        let workerd = dir.path().join("workerd");
        std::fs::write(&workerd, "").unwrap();
        let data_dir = tempfile::TempDir::new().unwrap();
        let sandbox = Sandbox::new(Settings {
            port_range: RANGE,
            api_port: None,

            s3_port: None,
            workerd,
            data_dir: data_dir.path().to_path_buf(),
            read_paths: vec![],
            api_apps: vec![],
        })
        .unwrap();
        let err = sandbox.prepare().await.unwrap_err();
        let io = err.downcast_ref::<io::Error>().unwrap();
        assert_eq!(io.kind(), io::ErrorKind::Unsupported, "{err}");
    }
}

#[cfg(all(test, target_os = "linux"))]
mod linux_tests {
    use std::ffi::CString;
    use std::net::{Ipv4Addr, TcpListener};
    use std::os::fd::{AsRawFd as _, BorrowedFd};
    use std::os::unix::ffi::OsStrExt as _;
    use std::os::unix::process::{CommandExt as _, ExitStatusExt as _};

    use super::*;

    /// Whether the kernel has Landlock ABI [`MIN_ABI`], after printing why
    /// `test` is skipped when it doesn't.
    fn has_landlock(test: &str) -> bool {
        match landlock::abi() {
            Ok(version) if version >= MIN_ABI => true,
            Ok(version) => {
                eprintln!("SKIPPED {test}: Landlock ABI {version} is older than {MIN_ABI}");
                false
            }
            Err(err) => {
                eprintln!("SKIPPED {test}: {err}");
                false
            }
        }
    }

    /// The errno of the last failed call, without allocating.
    fn errno() -> i32 {
        io::Error::last_os_error().raw_os_error().unwrap_or(-1)
    }

    /// Forks a child that sets no_new_privs, restricts itself to `ruleset`
    /// and exits with `run`'s result (255 if restricting failed), and waits
    /// for it. The child makes only async-signal-safe calls.
    fn in_restricted_child(ruleset: &Ruleset, run: &dyn Fn() -> i32) -> i32 {
        let fd = ruleset.as_raw_fd();
        // SAFETY: the child makes only syscalls before `_exit`.
        let pid = unsafe { libc::fork() };
        assert!(pid >= 0, "fork: {}", io::Error::last_os_error());
        if pid == 0 {
            // SAFETY: prctl and `_exit` are async-signal-safe.
            unsafe {
                if libc::prctl(libc::PR_SET_NO_NEW_PRIVS, 1, 0, 0, 0) != 0
                    || landlock::restrict_self(fd, 0).is_err()
                {
                    libc::_exit(255);
                }
                libc::_exit(run());
            }
        }
        let mut status = 0;
        // SAFETY: `pid` is our own child.
        assert_eq!(unsafe { libc::waitpid(pid, &mut status, 0) }, pid);
        assert!(libc::WIFEXITED(status), "child status {status}");
        libc::WEXITSTATUS(status)
    }

    /// 0 when `call` succeeds on a fresh TCP socket for the loopback
    /// `port`, else its errno.
    fn on_socket(
        port: u16,
        call: unsafe extern "C" fn(i32, *const libc::sockaddr, libc::socklen_t) -> i32,
    ) -> i32 {
        // SAFETY: plain socket calls on a descriptor this function owns.
        unsafe {
            let fd = libc::socket(libc::AF_INET, libc::SOCK_STREAM | libc::SOCK_CLOEXEC, 0);
            if fd < 0 {
                return errno();
            }
            let addr = libc::sockaddr_in {
                sin_family: libc::AF_INET as libc::sa_family_t,
                sin_port: port.to_be(),
                sin_addr: libc::in_addr {
                    s_addr: u32::from(Ipv4Addr::LOCALHOST).to_be(),
                },
                sin_zero: [0; 8],
            };
            let len = size_of::<libc::sockaddr_in>() as libc::socklen_t;
            let code = match call(fd, (&raw const addr).cast(), len) {
                0 => 0,
                _ => errno(),
            };
            libc::close(fd);
            code
        }
    }

    fn connect_errno(port: u16) -> i32 {
        on_socket(port, libc::connect)
    }

    fn bind_errno(port: u16) -> i32 {
        on_socket(port, libc::bind)
    }

    /// 0 when opening `path` with `flags` (and writing a byte, when it
    /// opens for writing) succeeds, else its errno.
    fn open_errno(path: &CString, flags: i32) -> i32 {
        // SAFETY: `path` is a C string; the descriptor is this function's.
        unsafe {
            let fd = libc::open(path.as_ptr(), flags | libc::O_CLOEXEC, 0o600);
            if fd < 0 {
                return errno();
            }
            let wrote =
                flags & libc::O_WRONLY == 0 || libc::write(fd, b"x".as_ptr().cast(), 1) == 1;
            let code = if wrote { 0 } else { errno() };
            libc::close(fd);
            code
        }
    }

    fn c_path(path: &Path) -> CString {
        CString::new(path.as_os_str().as_bytes()).unwrap()
    }

    /// 8 free loopback ports (2 whole blocks) from 21000 up, below the
    /// ephemeral range the test's other listeners take, or within
    /// `ORGANISM_TEST_PORT_RANGE` (`<first>-<last>`) when set, for a host
    /// whose firewall refuses loopback 20000-29999 as the harness does.
    fn free_range() -> PortRange {
        let (from, to): (u16, u16) = std::env::var("ORGANISM_TEST_PORT_RANGE")
            .ok()
            .and_then(|range| {
                let (first, last) = range.split_once('-')?;
                Some((first.trim().parse().ok()?, last.trim().parse().ok()?))
            })
            .unwrap_or((21000, 29000));
        (from..to.saturating_sub(7))
            .step_by(8)
            .find(|&first| {
                (first..first + 8)
                    .all(|port| TcpListener::bind((Ipv4Addr::LOCALHOST, port)).is_ok())
            })
            .map(|first| PortRange {
                first,
                last: first + 7,
            })
            .expect("8 free ports")
    }
}
