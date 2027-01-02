//! Confining each workerd Instance child to what it needs, with Linux Landlock.
//!
//! An Instance keeps organismd's uid, so its Landlock domain is all that keeps a
//! compromised Worker from organismd's state (other Apps' data directories,
//! tailscaled's state, the API socket) and from other Apps' Instance ports and
//! the TCP API port. The ruleset handles every filesystem right, TCP bind
//! and connect, and the signal and abstract UNIX socket scopes, and allows
//! only what [`Sandbox`] grants: connecting to any port but `portRange`,
//! the API's and `public.pingap.listen`'s (only to the bucket endpoint's for
//! an App whose calls go through its Outbound filter), binding its own slot's
//! ports and connecting to the other slot's cluster port, its data directory,
//! reading its credentials file, workerd and the libraries and host files it
//! reads.
//! Those port rules cover plain TCP only, so [`seccomp`] refuses the Instance
//! every internet socket but TCP and UDP, and TCP Fast Open sends.
//!
//! What to allow is planned by pure functions ([`connect_ports`],
//! [`filtered_connect_ports`], `Supervisor`'s instance ports, [`path_plan`]);
//! only [`Sandbox::prepare`] and [`BaseRuleset::for_workerd`] make syscalls,
//! which fail with [`std::io::ErrorKind::Unsupported`] off Linux.

pub mod landlock;
mod seccomp;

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
    ACCESS_FS_MAKE_SOCK, ACCESS_FS_READ_DIR, ACCESS_FS_READ_FILE, ACCESS_FS_RESOLVE_UNIX,
    ACCESS_FS_TRUNCATE, ACCESS_FS_WRITE_FILE, ACCESS_NET_BIND_TCP, ACCESS_NET_CONNECT_TCP, Ruleset,
    RulesetAttr, SCOPE_ABSTRACT_UNIX_SOCKET, SCOPE_SIGNAL,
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
    // tcmalloc's per-CPU caches look up the NUMA nodes, and abort workerd
    // when the lookup is denied rather than the directory missing.
    "/sys/devices/system/node",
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
    /// `public.pingap.listen`'s port, denied to every Instance.
    pub pingap_port: Option<u16>,
    /// The bucket endpoint's port when the endpoint is on loopback; allowed
    /// even inside the denied ports.
    pub s3_port: Option<u16>,
    /// The bucket endpoint's port wherever it is: with `endpoint_port`, all
    /// that an Instance behind its App's Outbound filter may connect to
    /// outside its own block.
    pub store_port: Option<u16>,
    /// organismd's own storage endpoint's port, which every Instance needs,
    /// behind a filter or not.
    pub endpoint_port: Option<u16>,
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
    /// The ports every Instance without an Outbound filter, and every filter,
    /// may connect to, about 55,000 of them.
    connect: Vec<u16>,
    /// Those an Instance behind its App's filter may connect to.
    filtered_connect: Vec<u16>,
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
        let connect = connect_ports(
            settings.port_range,
            &[settings.api_port, settings.pingap_port],
            settings.s3_port,
        )?;
        let filtered_connect =
            filtered_connect_ports(&connect, &[settings.store_port, settings.endpoint_port]);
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
            filtered_connect,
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
    /// With `filtered`, for an App whose Workers call out through its Outbound
    /// filter, it allows only the ports workerd itself connects to. Symlinks
    /// are resolved anew each time, so a resolver configuration that moved is
    /// followed.
    pub async fn prepare(&self, filtered: bool) -> anyhow::Result<BaseRuleset> {
        let plan = self.0.clone();
        tokio::task::spawn_blocking(move || {
            let connect = match filtered {
                true => &plan.filtered_connect,
                false => &plan.connect,
            };
            Plan::build(&plan, connect, &plan.paths)
        })
        .await
        .context("sandbox: building the ruleset")?
    }

    /// The whole ruleset of App `app`'s Outbound filter, which runs `program`
    /// and makes its socket in `socket_dir` (resolved): the ports an Instance
    /// without a filter may connect to and none to bind, what name resolution
    /// and TLS read, the socket of the App's own machine, which is all
    /// `machine_dir` (resolved) holds, and no other socket, workerd or
    /// `sandbox.readPaths`.
    pub async fn prepare_filter(
        &self,
        program: &Path,
        socket_dir: &Path,
        machine_dir: Option<&Path>,
        app: &str,
    ) -> anyhow::Result<Ruleset> {
        let plan = self.0.clone();
        let paths = filter_path_plan(program, |key| std::env::var_os(key));
        let (socket_dir, app) = (socket_dir.to_path_buf(), app.to_string());
        let machine_dir = machine_dir.map(Path::to_path_buf);
        tokio::task::spawn_blocking(move || {
            let base = Plan::build(&plan, &plan.connect, &paths)?;
            allow(&base.ruleset, &Grant::new(socket_dir, ACCESS_FS_MAKE_SOCK))?;
            // On the directory, as `allow_filter`'s is.
            if let Some(dir) = machine_dir {
                allow(&base.ruleset, &Grant::new(dir, ACCESS_FS_RESOLVE_UNIX))?;
            }
            base.allow_api_port(&app)?;
            Ok(base.ruleset)
        })
        .await
        .context("sandbox: building the outbound filter's ruleset")?
    }
}

impl Plan {
    fn build(self: &Arc<Self>, connect: &[u16], paths: &[Grant]) -> anyhow::Result<BaseRuleset> {
        let ruleset = Ruleset::create(&HANDLED).context("sandbox: creating a Landlock ruleset")?;
        for &port in connect {
            ruleset
                .add_net_port(port, ACCESS_NET_CONNECT_TCP)
                .with_context(|| format!("sandbox: allowing port {port}"))?;
        }
        let grants = resolve(paths)?;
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
    /// Adds the rules of a workerd Instance with data directory `instance_dir`,
    /// credentials file in `credentials_dir` and cluster port `cluster`: its
    /// directory, reading that file (a grant on the directory, since a
    /// rotation replaces the file by rename), binding that cluster port
    /// and connecting to the other slot's cluster port. An App with a private
    /// API binding may also connect to the authenticated API's bound port.
    /// Connecting to the one socket in `metrics_dir` is how it exports its
    /// spans; the grant is on the directory, since one on a socket file ends
    /// when the socket is made again. The child still adds
    /// `/proc/self` and restricts itself.
    #[allow(
        dead_code,
        reason = "the launcher is consumed by INFRA-445 and production wiring belongs to INFRA-446"
    )]
    pub fn for_workerd(
        self,
        program: &Path,
        instance_dir: &Path,
        credentials_dir: &Path,
        cluster: u16,
        api_app: Option<&str>,
        metrics_dir: Option<&Path>,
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
        allow(&self.ruleset, &Grant::new(credentials_dir, READ))?;
        if let Some(dir) = metrics_dir {
            allow(&self.ruleset, &Grant::new(dir, ACCESS_FS_RESOLVE_UNIX))?;
        }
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

    /// Lets the Instance connect to its App's Outbound filter, whose socket is
    /// all `dir` holds. A grant on the socket itself would end with it, and a
    /// filter that restarts makes a new one.
    pub fn allow_filter(&self, dir: &Path) -> anyhow::Result<()> {
        allow(&self.ruleset, &Grant::new(dir, ACCESS_FS_RESOLVE_UNIX))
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

/// The ports a filter, and an Instance without one whatever its block, may
/// connect to: every TCP port but `range` and `denied`, the TCP API's and
/// Pingap's, plus `s3`, the bucket endpoint's loopback port, even when it is
/// among them.
/// [`crate::config`] refuses an `s3` that is also Pingap's.
pub fn connect_ports(
    range: PortRange,
    denied: &[Option<u16>],
    s3: Option<u16>,
) -> anyhow::Result<Vec<u16>> {
    let denied = |port: u16| range.contains(port) || denied.contains(&Some(port));
    Ok((1..=u16::MAX)
        .filter(|&port| !denied(port) || s3 == Some(port))
        .collect())
}

/// The ports an Instance behind its App's Outbound filter may connect to
/// whatever its block: `stores`, the bucket endpoint's for its R2 proxy and
/// that of organismd's storage endpoint, unless `connect`, what any other
/// Instance gets, leaves one out. Its Workers' own calls go to the
/// filter's Unix socket, and workerd itself opens no other TCP connection but
/// to its peer and, for an App in `sandbox.apiApps`, to the TCP API, which
/// [`BaseRuleset::for_workerd`] adds. A name resolves over UDP or a resolver's
/// socket; DNS over TCP stays closed.
pub fn filtered_connect_ports(connect: &[u16], stores: &[Option<u16>]) -> Vec<u16> {
    (stores.iter().flatten().copied())
        .filter(|port| connect.contains(port))
        .collect()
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
    let mut plan = common_path_plan(program, env);
    plan.extend(HOST_READ.iter().map(|path| Grant::new(path, READ)));
    plan.extend(read_paths.iter().map(|path| Grant::new(path, READ)));
    plan
}

/// The paths an App's Outbound filter may reach but for its own socket's.
fn filter_path_plan(program: &Path, env: impl Fn(&str) -> Option<OsString>) -> Vec<Grant> {
    let mut plan = common_path_plan(program, env);
    plan.push(Grant::new("/dev/urandom", READ));
    plan
}

/// What `program` needs to run, resolve names and verify certificates.
fn common_path_plan(program: &Path, env: impl Fn(&str) -> Option<OsString>) -> Vec<Grant> {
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
    plan.push(Grant::new(
        "/dev/null",
        ACCESS_FS_READ_FILE | ACCESS_FS_WRITE_FILE,
    ));
    plan.extend(
        RESOLVER_SOCKETS
            .iter()
            .map(|path| Grant::new(path, ACCESS_FS_RESOLVE_UNIX)),
    );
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
/// `/proc/self`, sets `PR_SET_NO_NEW_PRIVS`, enforces `ruleset`, logging
/// denials after the exec, and gives up the sockets and sends its port rules
/// miss. It makes only syscalls and allocates nothing, so it is fit for
/// `pre_exec`; the ruleset's descriptor closes on exec.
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
        )?;
        seccomp::restrict_sockets()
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
    fn instances_connect_anywhere_but_the_port_range_and_the_api() {
        let ports = connect_ports(RANGE, &[Some(7000)], None).unwrap();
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

        let without_api = connect_ports(RANGE, &[None], None).unwrap();
        assert!(without_api.contains(&7000));
    }

    #[test]
    fn instances_cannot_connect_to_the_public_proxy() {
        let ports = connect_ports(RANGE, &[None, Some(8090)], None).unwrap();
        assert!(!ports.contains(&8090));
        assert!(ports.contains(&8089) && ports.contains(&8091));
    }

    #[test]
    fn a_loopback_s3_endpoint_is_reachable_even_among_the_denied_ports() {
        let ports = connect_ports(RANGE, &[Some(7000)], Some(20003)).unwrap();
        assert!(ports.contains(&20003));
        assert!(!ports.contains(&20002));
        assert!(ports.is_sorted());

        let ports = connect_ports(RANGE, &[Some(9000)], Some(9000)).unwrap();
        assert!(ports.contains(&9000));
    }

    #[test]
    fn a_filtered_instance_connects_only_to_the_store() {
        let connect = connect_ports(RANGE, &[Some(7000)], None).unwrap();
        assert_eq!(filtered_connect_ports(&connect, &[Some(443), None]), [443]);
        let stores = [Some(443), Some(40001)];
        assert_eq!(filtered_connect_ports(&connect, &stores), [443, 40001]);
        assert!(filtered_connect_ports(&connect, &[None, None]).is_empty());
        // Never a port that other Instances are denied.
        assert!(filtered_connect_ports(&connect, &[Some(7000)]).is_empty());
        assert!(filtered_connect_ports(&connect, &[Some(20003)]).is_empty());
        let loopback = connect_ports(RANGE, &[Some(7000)], Some(20003)).unwrap();
        assert_eq!(filtered_connect_ports(&loopback, &[Some(20003)]), [20003]);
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
        assert!(plan.contains(&Grant::new("/sys/devices/system/node", READ)));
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
            pingap_port: None,

            s3_port: None,
            store_port: None,
            endpoint_port: None,
            workerd: workerd.clone(),
            data_dir: data_dir.clone(),
            read_paths,
            api_apps: vec![],
        };
        Sandbox::new(settings(vec![])).unwrap();
        let err = Sandbox::new(settings(vec![dir.path().to_path_buf()])).unwrap_err();
        assert!(err.to_string().contains("overlaps dataDir"), "{err}");
    }

    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn an_instance_reads_its_credentials_but_never_changes_them() {
        if let Err(error) = check_abi() {
            assert!(
                std::env::var("ORGANISM_REQUIRE_SANDBOX").as_deref() != Ok("1"),
                "{error}"
            );
            eprintln!("SKIPPED an_instance_reads_its_credentials_but_never_changes_them: {error}");
            return;
        }
        let dir = tempfile::TempDir::new().unwrap();
        let root = dir.path().canonicalize().unwrap();
        let instance = root.join("data/apps/a/nodes/0");
        let own = root.join("data/apps/a/credentials/0");
        let other = root.join("data/apps/b/credentials/0");
        for path in [&instance, &own, &other] {
            std::fs::create_dir_all(path).unwrap();
        }
        for path in [&own, &other] {
            std::fs::write(path.join("aws-credentials"), "key").unwrap();
        }
        let workerd = root.join("workerd");
        std::fs::write(&workerd, "").unwrap();
        let sandbox = Sandbox::new(Settings {
            port_range: RANGE,
            api_port: None,
            pingap_port: None,
            s3_port: None,
            store_port: None,
            endpoint_port: None,
            workerd: workerd.clone(),
            data_dir: root.join("data"),
            read_paths: vec![],
            api_apps: vec![],
        })
        .unwrap();
        let script = r#"
            set -u
            fail() { echo "$1"; exit 1; }
            [ "$(cat "$OWN/aws-credentials")" = key ] || fail "can't read its own"
            echo x > "$INSTANCE/file" || fail "can't write its data directory"
            ln -s "$OTHER" "$INSTANCE/link" || fail "can't link in its data directory"
            if cat "$OTHER/aws-credentials"; then fail "reads another App's"; fi
            if echo x >> "$OWN/aws-credentials"; then fail "writes"; fi
            if echo x > "$OWN/new"; then fail "creates"; fi
            if ln -s "$OTHER" "$OWN/link"; then fail "links"; fi
            if rm -f "$OWN/aws-credentials"; then fail "removes"; fi
            if mv "$OWN" "$INSTANCE/moved"; then fail "moves"; fi
            exit 0
        "#;
        let ruleset = sandbox
            .prepare(false)
            .await
            .unwrap()
            .for_workerd(&workerd, &instance, &own, RANGE.first + 1, None, None)
            .unwrap();
        let mut command = tokio::process::Command::new("sh");
        command
            .args(["-c", script])
            .env("OWN", &own)
            .env("OTHER", &other)
            .env("INSTANCE", &instance)
            .current_dir(&instance);
        // SAFETY: the closure makes only syscalls and allocates nothing.
        unsafe { command.pre_exec(confinement(ruleset)) };
        let output = command.output().await.unwrap();
        assert!(output.status.success(), "{output:?}");
        assert_eq!(
            std::fs::read_to_string(own.join("aws-credentials")).unwrap(),
            "key"
        );
        assert_eq!(std::fs::read_dir(&own).unwrap().count(), 1);
    }

    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn an_outbound_filter_makes_its_socket_and_reaches_nothing_of_organismds() {
        if let Err(error) = check_abi() {
            assert!(
                std::env::var("ORGANISM_REQUIRE_SANDBOX").as_deref() != Ok("1"),
                "{error}"
            );
            eprintln!(
                "SKIPPED an_outbound_filter_makes_its_socket_and_reaches_nothing_of_organismds: {error}"
            );
            return;
        }
        let dir = tempfile::TempDir::new().unwrap();
        let root = dir.path().canonicalize().unwrap();
        let (data, own, other) = (root.join("data"), root.join("own"), root.join("other"));
        let machine = root.join("machine");
        for path in [&data, &own, &other, &machine] {
            std::fs::create_dir(path).unwrap();
        }
        std::fs::write(data.join("secret"), "key").unwrap();
        let _listeners =
            [&other, &machine].map(|dir| std::os::unix::net::UnixListener::bind(dir.join("s")));
        let denied = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let api = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let open = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = |listener: &std::net::TcpListener| listener.local_addr().unwrap().port();
        let workerd = root.join("workerd");
        std::fs::write(&workerd, "").unwrap();
        let sandbox = Sandbox::new(Settings {
            port_range: PortRange {
                first: port(&denied),
                last: port(&denied),
            },
            api_port: Some(port(&api)),
            pingap_port: None,
            s3_port: None,
            store_port: None,
            endpoint_port: None,
            workerd: workerd.clone(),
            data_dir: data.clone(),
            read_paths: vec![],
            api_apps: vec!["admin".into()],
        })
        .unwrap();
        let script = r#"
use Socket;
my ($data, $own, $other, $machine, $denied, $api, $open) = @ARGV;
sub report { print "$_[0]: ", $_[1] ? "ok" : "refused", "\n"; }
sub tcp {
    socket(my $socket, PF_INET, SOCK_STREAM, 0) or die;
    connect($socket, sockaddr_in($_[0], INADDR_LOOPBACK));
}
sub unix { socket(my $socket, PF_UNIX, SOCK_STREAM, 0) or die; $socket }
report("read a secret", open(my $secret, "<", "$data/secret"));
report("listen", bind(unix(), sockaddr_un("$own/s")));
report("write", open(my $file, ">", "$own/file"));
report("listen elsewhere", bind(unix(), sockaddr_un("$other/t")));
report("another's socket", connect(unix(), sockaddr_un("$other/s")));
report("its machine's socket", connect(unix(), sockaddr_un("$machine/s")));
report("an Instance", tcp($denied));
report("the API", tcp($api));
report("the outside", tcp($open));
socket(my $udp, PF_INET, SOCK_DGRAM, 0) or die;
report("an address of this host", bind($udp, sockaddr_in(0, INADDR_LOOPBACK)));
"#;
        for (app, reaches_api) in [("shop", "refused"), ("admin", "ok")] {
            let ruleset = (sandbox.prepare_filter(&workerd, &own, Some(&machine), app))
                .await
                .unwrap();
            let mut command = tokio::process::Command::new("perl");
            command
                .args(["-e", script])
                .args([&data, &own, &other, &machine])
                .args([&denied, &api, &open].map(|listener| port(listener).to_string()))
                .current_dir("/");
            // SAFETY: the closure makes only syscalls and allocates nothing.
            unsafe { command.pre_exec(confinement(ruleset)) };
            let output = command.output().await.unwrap();
            assert_eq!(
                String::from_utf8_lossy(&output.stdout),
                format!(
                    "read a secret: refused
listen: ok
write: refused
listen elsewhere: refused
another's socket: refused
its machine's socket: ok
an Instance: refused
the API: {reaches_api}
the outside: ok
an address of this host: ok
"
                ),
                "{output:?}"
            );
            std::fs::remove_file(own.join("s")).unwrap();
        }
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
            pingap_port: None,

            s3_port: None,
            store_port: None,
            endpoint_port: None,
            workerd,
            data_dir: data_dir.path().to_path_buf(),
            read_paths: vec![],
            api_apps: vec![],
        })
        .unwrap();
        let err = sandbox.prepare(false).await.unwrap_err();
        let io = err.downcast_ref::<io::Error>().unwrap();
        assert_eq!(io.kind(), io::ErrorKind::Unsupported, "{err}");
    }
}
