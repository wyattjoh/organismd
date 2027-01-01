//! Helpers every child process organismd runs shares.

use std::ffi::OsString;

use tokio::process::Command;

use crate::sandbox::landlock::Ruleset;

/// The only environment a child inherits from organismd: enough to find
/// programs and trust TLS certificates. The rest, such as the API token, the
/// secrets identity, or any other credential in the daemon's environment,
/// must never reach it.
pub(crate) const INHERITED_ENV: &[&str] = &[
    "PATH",
    "HOME",
    "TMPDIR",
    "SSL_CERT_FILE",
    "SSL_CERT_DIR",
    "NIX_SSL_CERT_FILE",
];

/// macOS's `OPEN_MAX`: it refuses a higher soft limit when the hard one is
/// unlimited.
const MACOS_OPEN_MAX: libc::rlim_t = 10_240;

/// Below this, an App at the limit of 256 Durable Object classes may not
/// start: workerd holds about five files for each while it opens them.
const ENOUGH_OPEN_FILES: libc::rlim_t = 2048;

/// The limits on open files a child gets: organismd's own, with the soft limit
/// raised to the hard one, which organismd never raises.
fn open_files() -> std::io::Result<libc::rlimit> {
    let mut limit = libc::rlimit {
        rlim_cur: 0,
        rlim_max: 0,
    };
    // SAFETY: `limit` is a valid rlimit to write to.
    if unsafe { libc::getrlimit(libc::RLIMIT_NOFILE, &mut limit) } != 0 {
        return Err(std::io::Error::last_os_error());
    }
    let raised = if cfg!(target_os = "macos") {
        limit.rlim_max.min(MACOS_OPEN_MAX)
    } else {
        limit.rlim_max
    };
    limit.rlim_cur = limit.rlim_cur.max(raised);
    Ok(limit)
}

/// What to add to a failed start when the limit on open files may explain it.
/// workerd reports that limit in several ways, one of them the same as for a
/// lost lease, so this goes by the limit and not by what workerd printed.
pub(crate) fn open_files_hint() -> Option<String> {
    let limit = open_files().ok()?.rlim_cur;
    (limit < ENOUGH_OPEN_FILES).then(|| {
        format!(
            "an Instance can hold only {limit} open files, organismd's hard limit, and needs about 5 for each Durable Object class to start; raise that limit (LimitNOFILE under systemd, ulimit -Hn in a shell) if the App has many"
        )
    })
}

/// Makes the child die with organismd and live in its own process group, so
/// only organismd decides when it stops, and raises its soft limit on open
/// files to the hard one.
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
    // The usual soft limit of 1024 is too low for an App with many Durable
    // Object classes, and for Pingap under load. Best effort: most children
    // need no more than they inherit.
    if let Ok(limit) = open_files() {
        // SAFETY: the closure makes one async-signal-safe syscall.
        unsafe {
            command.pre_exec(move || {
                libc::setrlimit(libc::RLIMIT_NOFILE, &limit);
                Ok(())
            });
        }
    }
    // After the parent-death signal, so a child organismd lost dies however
    // it was confined. Never reached off Linux: organismd refuses to start
    // with `sandbox.mode` `landlock` there.
    if let Some(ruleset) = sandbox {
        // SAFETY: the closure makes only syscalls and allocates nothing.
        unsafe {
            command.pre_exec(crate::sandbox::confinement(ruleset));
        }
    }
}

/// Keeps every descriptor but the standard three from the program the child
/// runs. organismd opens its own close-on-exec, but may have inherited others.
pub(crate) fn close_inherited(command: &mut Command) {
    // Off Linux nothing confines the child anyway.
    #[cfg(not(target_os = "linux"))]
    let _ = command;
    // SAFETY: the closure makes one async-signal-safe syscall.
    #[cfg(target_os = "linux")]
    unsafe {
        command.pre_exec(|| {
            let flags = libc::CLOSE_RANGE_CLOEXEC;
            match libc::syscall(libc::SYS_close_range, 3u32, u32::MAX, flags) {
                0 => Ok(()),
                _ => Err(std::io::Error::last_os_error()),
            }
        });
    }
}

/// The [`INHERITED_ENV`] variables set in organismd's own environment, with
/// their values.
pub(crate) fn inherited_env() -> impl Iterator<Item = (&'static str, OsString)> {
    INHERITED_ENV
        .iter()
        .filter_map(|key| Some((*key, std::env::var_os(key)?)))
}

/// Those of [`inherited_env`] that say where the CA certificates are.
pub(crate) fn ca_env() -> impl Iterator<Item = (&'static str, OsString)> {
    inherited_env().filter(|(key, _)| key.starts_with("SSL_CERT_"))
}
