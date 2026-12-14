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

/// The [`INHERITED_ENV`] variables set in organismd's own environment, with
/// their values.
pub(crate) fn inherited_env() -> impl Iterator<Item = (&'static str, OsString)> {
    INHERITED_ENV
        .iter()
        .filter_map(|key| Some((*key, std::env::var_os(key)?)))
}
