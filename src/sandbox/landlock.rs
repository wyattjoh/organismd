//! A thin layer over Linux Landlock's three syscalls, made through
//! `libc::syscall` so no crate stands between organismd and the kernel.
//!
//! The constants and structures follow `include/uapi/linux/landlock.h` as of
//! Linux v7.2 (Landlock ABI 10), and cover what ABI 9 (Linux 7.1) offers;
//! ABI 10's UDP rights and quiet rules are left out. Elsewhere than Linux
//! every call fails with [`io::ErrorKind::Unsupported`].
#![allow(
    dead_code,
    reason = "mirrors the whole UAPI header; the Instance policy uses part of it"
)]

use std::fmt;
use std::io;
use std::os::fd::{AsFd, AsRawFd, BorrowedFd, FromRawFd as _, OwnedFd, RawFd};

/// [`abi`]'s flag to `landlock_create_ruleset`: return the ABI version
/// instead of a ruleset.
pub const CREATE_RULESET_VERSION: u32 = 1 << 0;

/// Execute a file.
pub const ACCESS_FS_EXECUTE: u64 = 1 << 0;
/// Open a file with write access.
pub const ACCESS_FS_WRITE_FILE: u64 = 1 << 1;
/// Open a file with read access.
pub const ACCESS_FS_READ_FILE: u64 = 1 << 2;
/// Open a directory or list its content.
pub const ACCESS_FS_READ_DIR: u64 = 1 << 3;
/// Remove an empty directory or rename one.
pub const ACCESS_FS_REMOVE_DIR: u64 = 1 << 4;
/// Unlink or rename a file.
pub const ACCESS_FS_REMOVE_FILE: u64 = 1 << 5;
/// Create, rename or link a character device.
pub const ACCESS_FS_MAKE_CHAR: u64 = 1 << 6;
/// Create or rename a directory.
pub const ACCESS_FS_MAKE_DIR: u64 = 1 << 7;
/// Create, rename or link a regular file.
pub const ACCESS_FS_MAKE_REG: u64 = 1 << 8;
/// Create, rename or link a UNIX domain socket.
pub const ACCESS_FS_MAKE_SOCK: u64 = 1 << 9;
/// Create, rename or link a named pipe.
pub const ACCESS_FS_MAKE_FIFO: u64 = 1 << 10;
/// Create, rename or link a block device.
pub const ACCESS_FS_MAKE_BLOCK: u64 = 1 << 11;
/// Create, rename or link a symbolic link.
pub const ACCESS_FS_MAKE_SYM: u64 = 1 << 12;
/// Link or rename a file from or to a different directory (ABI 2).
pub const ACCESS_FS_REFER: u64 = 1 << 13;
/// Truncate a file (ABI 3).
pub const ACCESS_FS_TRUNCATE: u64 = 1 << 14;
/// Invoke `ioctl` on an opened character or block device (ABI 5).
pub const ACCESS_FS_IOCTL_DEV: u64 = 1 << 15;
/// Look up a pathname UNIX domain socket, to connect or send to it (ABI 9).
pub const ACCESS_FS_RESOLVE_UNIX: u64 = 1 << 16;

/// Bind a TCP socket to a local port (ABI 4).
pub const ACCESS_NET_BIND_TCP: u64 = 1 << 0;
/// Connect a TCP socket to a remote port (ABI 4).
pub const ACCESS_NET_CONNECT_TCP: u64 = 1 << 1;

/// Deny connecting to an abstract UNIX socket created outside the domain
/// (ABI 6).
pub const SCOPE_ABSTRACT_UNIX_SOCKET: u64 = 1 << 0;
/// Deny sending a signal to a process outside the domain (ABI 6).
pub const SCOPE_SIGNAL: u64 = 1 << 1;

/// [`restrict_self`] flag: don't log denials in the calling process until it
/// execs (ABI 7).
pub const RESTRICT_SELF_LOG_SAME_EXEC_OFF: u32 = 1 << 0;
/// [`restrict_self`] flag: log denials after the process execs, which the
/// kernel doesn't by default (ABI 7).
pub const RESTRICT_SELF_LOG_NEW_EXEC_ON: u32 = 1 << 1;
/// [`restrict_self`] flag: don't log denials of nested domains (ABI 7).
pub const RESTRICT_SELF_LOG_SUBDOMAINS_OFF: u32 = 1 << 2;

/// `enum landlock_rule_type`: a [`PathBeneathAttr`] rule.
pub const RULE_PATH_BENEATH: u32 = 1;
/// `enum landlock_rule_type`: a [`NetPortAttr`] rule.
pub const RULE_NET_PORT: u32 = 2;

/// `struct landlock_ruleset_attr`: the rights a ruleset handles, denied
/// unless a rule allows them, and the scopes it restricts. ABI 10 appends
/// `quiet_*` fields; the kernel reads a shorter structure as though they were
/// zero.
#[repr(C)]
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct RulesetAttr {
    /// `ACCESS_FS_*` rights the ruleset handles.
    pub handled_access_fs: u64,
    /// `ACCESS_NET_*` rights the ruleset handles.
    pub handled_access_net: u64,
    /// `SCOPE_*` restrictions.
    pub scoped: u64,
}

/// `struct landlock_path_beneath_attr`, packed in the kernel's header too.
#[repr(C, packed)]
#[derive(Debug, Clone, Copy)]
pub struct PathBeneathAttr {
    /// `ACCESS_FS_*` rights allowed beneath `parent_fd`.
    pub allowed_access: u64,
    /// The directory (or file) the rule covers, preferably opened `O_PATH`.
    pub parent_fd: i32,
}

/// `struct landlock_net_port_attr`.
#[repr(C)]
#[derive(Debug, Clone, Copy)]
pub struct NetPortAttr {
    /// `ACCESS_NET_*` rights allowed on `port`.
    pub allowed_access: u64,
    /// The port, in host byte order.
    pub port: u64,
}

/// Why this host has no Landlock, as [`abi`] reports it inside an
/// [`io::ErrorKind::Unsupported`] error.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Unavailable {
    /// The kernel was built without Landlock (`ENOSYS`).
    NotBuilt,
    /// Landlock was built but isn't enabled at boot, such as when `lsm=`
    /// leaves it out (`EOPNOTSUPP`).
    Disabled,
    /// Landlock exists only on Linux.
    NotLinux,
}

impl fmt::Display for Unavailable {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::NotBuilt => "the kernel was built without Landlock",
            Self::Disabled => "Landlock is not enabled in this kernel",
            Self::NotLinux => "Landlock is only available on Linux",
        })
    }
}

impl std::error::Error for Unavailable {}

impl From<Unavailable> for io::Error {
    fn from(unavailable: Unavailable) -> Self {
        io::Error::new(io::ErrorKind::Unsupported, unavailable)
    }
}

/// The [`Unavailable`] reason behind an error from [`abi`], if it is one.
pub fn unavailable(err: &io::Error) -> Option<Unavailable> {
    err.get_ref()?.downcast_ref().copied()
}

/// The running kernel's Landlock ABI version, or an [`Unavailable`] error
/// (see [`unavailable`]) when it has none.
pub fn abi() -> io::Result<u32> {
    let version = sys::create_ruleset(std::ptr::null(), 0, CREATE_RULESET_VERSION).map_err(
        |err| match err.raw_os_error() {
            Some(libc::ENOSYS) => Unavailable::NotBuilt.into(),
            Some(libc::EOPNOTSUPP) => Unavailable::Disabled.into(),
            _ => err,
        },
    )?;
    Ok(version as u32)
}

/// A Landlock ruleset, being built up rule by rule before
/// [`restrict_self`] enforces it.
///
/// The kernel opens its descriptor close-on-exec, so it is still open in a
/// forked child's `pre_exec` but never reaches the program that child runs.
#[derive(Debug)]
pub struct Ruleset(OwnedFd);

impl Ruleset {
    /// Creates a ruleset handling `attr`'s rights and scopes.
    pub fn create(attr: &RulesetAttr) -> io::Result<Self> {
        let fd = sys::create_ruleset(attr, size_of::<RulesetAttr>(), 0)?;
        // SAFETY: the kernel just opened `fd` for this ruleset alone.
        Ok(Self(unsafe { OwnedFd::from_raw_fd(fd as RawFd) }))
    }

    /// Allows `allowed_access` (`ACCESS_FS_*`) on `parent` and everything
    /// beneath it.
    pub fn add_path_beneath(&self, parent: BorrowedFd<'_>, allowed_access: u64) -> io::Result<()> {
        let attr = PathBeneathAttr {
            allowed_access,
            parent_fd: parent.as_raw_fd(),
        };
        sys::add_rule(
            self.0.as_raw_fd(),
            RULE_PATH_BENEATH,
            (&raw const attr).cast(),
        )
    }

    /// Allows `allowed_access` (`ACCESS_NET_*`) on TCP `port`.
    pub fn add_net_port(&self, port: u16, allowed_access: u64) -> io::Result<()> {
        let attr = NetPortAttr {
            allowed_access,
            port: port.into(),
        };
        sys::add_rule(self.0.as_raw_fd(), RULE_NET_PORT, (&raw const attr).cast())
    }
}

impl AsFd for Ruleset {
    fn as_fd(&self) -> BorrowedFd<'_> {
        self.0.as_fd()
    }
}

impl AsRawFd for Ruleset {
    fn as_raw_fd(&self) -> RawFd {
        self.0.as_raw_fd()
    }
}

/// Confines the calling thread, and everything it later starts, to the
/// ruleset open on `ruleset`, with `RESTRICT_SELF_*` `flags`.
///
/// The thread must have set `PR_SET_NO_NEW_PRIVS` or hold `CAP_SYS_ADMIN`.
/// It makes one syscall and allocates nothing, even on error, so it is
/// async-signal-safe and fit for a forked child's `pre_exec`.
pub fn restrict_self(ruleset: RawFd, flags: u32) -> io::Result<()> {
    sys::restrict_self(ruleset, flags)
}

#[cfg(target_os = "linux")]
mod sys {
    //! The raw syscalls. Landlock's numbers are the same on every
    //! architecture organismd runs on (they come after the unified table's
    //! 424).

    use std::io;
    use std::os::fd::RawFd;

    use super::RulesetAttr;

    const SYS_LANDLOCK_CREATE_RULESET: libc::c_long = 444;
    const SYS_LANDLOCK_ADD_RULE: libc::c_long = 445;
    const SYS_LANDLOCK_RESTRICT_SELF: libc::c_long = 446;

    /// The syscall's return value, or the errno it set, which
    /// `last_os_error` carries without allocating.
    fn check(ret: libc::c_long) -> io::Result<libc::c_long> {
        if ret < 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(ret)
    }

    pub(super) fn create_ruleset(
        attr: *const RulesetAttr,
        size: usize,
        flags: u32,
    ) -> io::Result<libc::c_long> {
        // SAFETY: `attr` is null with a size of 0, or points to `size`
        // readable bytes.
        check(unsafe { libc::syscall(SYS_LANDLOCK_CREATE_RULESET, attr, size, flags) })
    }

    pub(super) fn add_rule(
        ruleset: RawFd,
        rule_type: u32,
        attr: *const libc::c_void,
    ) -> io::Result<()> {
        // SAFETY: `attr` points to the structure `rule_type` names.
        check(unsafe { libc::syscall(SYS_LANDLOCK_ADD_RULE, ruleset, rule_type, attr, 0u32) })
            .map(drop)
    }

    pub(super) fn restrict_self(ruleset: RawFd, flags: u32) -> io::Result<()> {
        // SAFETY: the kernel checks the descriptor and flags.
        check(unsafe { libc::syscall(SYS_LANDLOCK_RESTRICT_SELF, ruleset, flags) }).map(drop)
    }
}

#[cfg(not(target_os = "linux"))]
mod sys {
    //! Landlock exists only on Linux.

    use std::io;
    use std::os::fd::RawFd;

    use super::{RulesetAttr, Unavailable};

    pub(super) fn create_ruleset(
        _attr: *const RulesetAttr,
        _size: usize,
        _flags: u32,
    ) -> io::Result<libc::c_long> {
        Err(Unavailable::NotLinux.into())
    }

    pub(super) fn add_rule(
        _ruleset: RawFd,
        _rule_type: u32,
        _attr: *const libc::c_void,
    ) -> io::Result<()> {
        Err(Unavailable::NotLinux.into())
    }

    /// Allocation-free like Linux's.
    pub(super) fn restrict_self(_ruleset: RawFd, _flags: u32) -> io::Result<()> {
        Err(io::ErrorKind::Unsupported.into())
    }
}

#[cfg(all(test, target_os = "linux"))]
mod tests {
    use std::net::{Ipv4Addr, TcpListener, TcpStream};
    use std::os::fd::OwnedFd;
    use std::time::{Duration, Instant};

    use super::*;

    /// The kernel's ABI version, or `None` after printing why the test is
    /// skipped when Landlock is missing or older than `needed`.
    fn abi_at_least(test: &str, needed: u32) -> Option<u32> {
        match abi() {
            Ok(version) if version >= needed => Some(version),
            Ok(version) => {
                eprintln!("SKIPPED {test}: Landlock ABI {version} is older than {needed}");
                None
            }
            Err(err) => {
                eprintln!("SKIPPED {test}: {err}");
                None
            }
        }
    }

    /// Forks a child that sets no_new_privs, restricts itself to `ruleset`
    /// and exits with `run`'s result (255 if restricting failed), and waits
    /// for it. The child makes only async-signal-safe calls.
    fn in_restricted_child(ruleset: &Ruleset, run: impl FnOnce() -> i32) -> i32 {
        let fd = ruleset.as_raw_fd();
        // SAFETY: the child makes only syscalls before `_exit`.
        let pid = unsafe { libc::fork() };
        assert!(pid >= 0, "fork: {}", io::Error::last_os_error());
        if pid == 0 {
            // SAFETY: prctl and `_exit` are async-signal-safe.
            unsafe {
                if libc::prctl(libc::PR_SET_NO_NEW_PRIVS, 1, 0, 0, 0) != 0
                    || restrict_self(fd, 0).is_err()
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

    /// 0 when a TCP connect to the loopback `port` succeeds, else its errno,
    /// without allocating.
    fn connect_errno(port: u16) -> i32 {
        let errno = || io::Error::last_os_error().raw_os_error().unwrap_or(-1);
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
            let code = match libc::connect(
                fd,
                (&raw const addr).cast(),
                size_of::<libc::sockaddr_in>() as libc::socklen_t,
            ) {
                0 => 0,
                _ => errno(),
            };
            libc::close(fd);
            code
        }
    }

    #[test]
    fn abi_is_a_version_or_a_typed_unavailable() {
        match abi() {
            Ok(version) => assert!(version >= 1, "ABI {version}"),
            Err(err) => {
                assert_eq!(err.kind(), io::ErrorKind::Unsupported, "{err}");
                assert!(unavailable(&err).is_some(), "{err}");
                eprintln!("SKIPPED abi_is_a_version_or_a_typed_unavailable: {err}");
            }
        }
    }

    #[test]
    fn a_ruleset_is_close_on_exec() {
        if abi_at_least("a_ruleset_is_close_on_exec", 1).is_none() {
            return;
        }
        let ruleset = Ruleset::create(&RulesetAttr {
            handled_access_fs: ACCESS_FS_EXECUTE,
            ..RulesetAttr::default()
        })
        .unwrap();
        // SAFETY: F_GETFD on a descriptor the ruleset owns.
        let flags = unsafe { libc::fcntl(ruleset.as_raw_fd(), libc::F_GETFD) };
        assert!(flags >= 0 && flags & libc::FD_CLOEXEC != 0, "flags {flags}");
    }

    #[test]
    fn a_child_connects_only_to_allowed_ports() {
        if abi_at_least("a_child_connects_only_to_allowed_ports", 4).is_none() {
            return;
        }
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        let port = listener.local_addr().unwrap().port();
        let attr = RulesetAttr {
            handled_access_net: ACCESS_NET_CONNECT_TCP,
            ..RulesetAttr::default()
        };

        let denied = Ruleset::create(&attr).unwrap();
        assert_eq!(
            in_restricted_child(&denied, || connect_errno(port)),
            libc::EACCES
        );

        let allowed = Ruleset::create(&attr).unwrap();
        allowed.add_net_port(port, ACCESS_NET_CONNECT_TCP).unwrap();
        assert_eq!(in_restricted_child(&allowed, || connect_errno(port)), 0);

        // The restriction stayed in the children.
        TcpStream::connect((Ipv4Addr::LOCALHOST, port)).unwrap();
    }

    /// Times a ruleset like an Instance's: every TCP port but a 10,000-port
    /// range, and a few paths.
    #[test]
    #[ignore = "benchmark; run explicitly on the Landlock host"]
    fn bench_a_ruleset_of_every_port_but_a_range() {
        if abi_at_least("bench_a_ruleset_of_every_port_but_a_range", 4).is_none() {
            return;
        }
        let excluded = 20000..=29999;
        let started = Instant::now();
        let ruleset = Ruleset::create(&RulesetAttr {
            handled_access_fs: ACCESS_FS_EXECUTE | ACCESS_FS_READ_FILE | ACCESS_FS_READ_DIR,
            handled_access_net: ACCESS_NET_BIND_TCP | ACCESS_NET_CONNECT_TCP,
            ..RulesetAttr::default()
        })
        .unwrap();
        let mut rules = 0;
        for port in (1..=u16::MAX).filter(|port| !excluded.contains(port)) {
            ruleset.add_net_port(port, ACCESS_NET_CONNECT_TCP).unwrap();
            rules += 1;
        }
        for path in ["/usr", "/etc", "/tmp", "/proc/self"] {
            let Ok(dir) = std::fs::File::open(path) else {
                continue;
            };
            let dir = OwnedFd::from(dir);
            ruleset
                .add_path_beneath(dir.as_fd(), ACCESS_FS_READ_FILE | ACCESS_FS_READ_DIR)
                .unwrap();
            rules += 1;
        }
        let built = started.elapsed();

        // The child reports how long restrict_self took, in microseconds,
        // through a pipe, since an exit code holds only a byte.
        let mut pipe = [0; 2];
        // SAFETY: `pipe` has room for both descriptors.
        assert_eq!(
            unsafe { libc::pipe2(pipe.as_mut_ptr(), libc::O_CLOEXEC) },
            0
        );
        let [read, write] = pipe;
        let fd = ruleset.as_raw_fd();
        // SAFETY: the child makes only syscalls before `_exit`.
        let pid = unsafe { libc::fork() };
        assert!(pid >= 0);
        if pid == 0 {
            // SAFETY: prctl, clock_gettime, write and `_exit` are
            // async-signal-safe.
            unsafe {
                if libc::prctl(libc::PR_SET_NO_NEW_PRIVS, 1, 0, 0, 0) != 0 {
                    libc::_exit(255);
                }
                let started = Instant::now();
                if restrict_self(fd, 0).is_err() {
                    libc::_exit(254);
                }
                let micros = started.elapsed().as_micros() as u64;
                let bytes = micros.to_ne_bytes();
                libc::write(write, bytes.as_ptr().cast(), bytes.len());
                libc::_exit(0);
            }
        }
        // SAFETY: closing our copy of the write end.
        unsafe { libc::close(write) };
        let mut bytes = [0u8; 8];
        // SAFETY: `bytes` has room for the 8 bytes read.
        let read_len = unsafe { libc::read(read, bytes.as_mut_ptr().cast(), bytes.len()) };
        let mut status = 0;
        // SAFETY: `pid` is our own child; `read` is ours to close.
        unsafe {
            libc::waitpid(pid, &mut status, 0);
            libc::close(read);
        }
        assert!(
            libc::WIFEXITED(status) && libc::WEXITSTATUS(status) == 0,
            "child status {status}"
        );
        assert_eq!(read_len, 8);
        let restricted = Duration::from_micros(u64::from_ne_bytes(bytes));
        println!(
            "landlock ABI {}: built {rules} rules in {built:?}; restrict_self took {restricted:?}",
            abi().unwrap()
        );
    }
}
