//! workerd runtime integration.

pub mod cgroup;
#[allow(
    dead_code,
    reason = "the producer seam is consumed by INFRA-446 lifecycle wiring"
)]
pub mod config;
pub mod launcher;

use std::os::unix::fs::PermissionsExt as _;
use std::path::PathBuf;
use std::process::Command;

use anyhow::{Context, bail};

pub const VERSION: &str = include_str!("workerd-version").trim_ascii();

/// Refuses to start against a workerd other than the one packaged with organismd.
pub fn check_version() -> anyhow::Result<()> {
    check_program_version("workerd", VERSION)
}

/// Resolve the executable before granting it to the sandbox or spawning it.
pub fn locate() -> anyhow::Result<PathBuf> {
    let path = std::env::var_os("PATH").unwrap_or_default();
    let found = std::env::split_paths(&path)
        .map(|dir| dir.join("workerd"))
        .find(|candidate| {
            std::fs::metadata(candidate).is_ok_and(|metadata| {
                metadata.is_file() && metadata.permissions().mode() & 0o111 != 0
            })
        })
        .context("find workerd on PATH; is workerd installed?")?;
    found.canonicalize().context("resolve workerd executable")
}

fn check_program_version(program: &str, pinned: &str) -> anyhow::Result<()> {
    let output = Command::new(program)
        .arg("--version")
        .output()
        .with_context(|| format!("run `{program} --version`"))?;
    if !output.status.success() {
        bail!(
            "`{program} --version` failed ({}): {}",
            output.status,
            String::from_utf8_lossy(&output.stderr).trim()
        );
    }

    let stdout = String::from_utf8_lossy(&output.stdout);
    let found = stdout
        .lines()
        .find_map(|line| line.trim().strip_prefix("workerd "))
        .unwrap_or(stdout.trim());
    let release_date = release_date(pinned)?;
    if found != release_date {
        bail!(
            "workerd on PATH is version {found}, but organismd requires release {release_date} ({pinned})"
        );
    }
    Ok(())
}

fn release_date(version: &str) -> anyhow::Result<String> {
    let Some(date) = version
        .strip_prefix("1.")
        .and_then(|version| version.split_once('.').map(|(date, _)| date))
    else {
        bail!("invalid pinned workerd version: {version}");
    };
    if date.len() != 8 || !date.bytes().all(|byte| byte.is_ascii_digit()) {
        bail!("invalid pinned workerd version: {version}");
    }
    Ok(format!("{}-{}-{}", &date[..4], &date[4..6], &date[6..8]))
}

#[cfg(test)]
mod tests {
    use std::os::unix::fs::PermissionsExt as _;

    use tempfile::tempdir;

    use super::check_program_version;

    /// A freshly written script can fail to exec with ETXTBSY ("Text file
    /// busy") while another test thread forks: the child briefly holds the
    /// write descriptor this thread has already closed. Retry only that error.
    fn check(program: &std::path::Path, pinned: &str) -> anyhow::Result<()> {
        let mut attempts = 0;
        loop {
            let result = check_program_version(program.to_str().unwrap(), pinned);
            let busy = result.as_ref().err().is_some_and(|error| {
                error.chain().any(|cause| {
                    cause
                        .downcast_ref::<std::io::Error>()
                        .is_some_and(|io| io.raw_os_error() == Some(libc::ETXTBSY))
                })
            });
            attempts += 1;
            if !busy || attempts >= 50 {
                return result;
            }
            std::thread::sleep(std::time::Duration::from_millis(20));
        }
    }

    #[test]
    fn accepts_the_pinned_workerd_version() {
        let directory = tempdir().unwrap();
        let program = directory.path().join("workerd");
        std::fs::write(&program, "#!/bin/sh\nprintf 'workerd 2026-12-01\\n'\n").unwrap();
        std::fs::set_permissions(&program, std::fs::Permissions::from_mode(0o755)).unwrap();

        assert!(check(&program, "1.20261201.1").is_ok());
    }

    #[test]
    fn refuses_a_mismatched_workerd_version() {
        let directory = tempdir().unwrap();
        let program = directory.path().join("workerd");
        std::fs::write(&program, "#!/bin/sh\nprintf 'workerd 2026-11-30\\n'\n").unwrap();
        std::fs::set_permissions(&program, std::fs::Permissions::from_mode(0o755)).unwrap();

        let error = check(&program, "1.20261201.1").unwrap_err();
        assert!(error.to_string().contains("version 2026-11-30"));
        assert!(
            error
                .to_string()
                .contains("requires release 2026-12-01 (1.20261201.1)")
        );
    }
}
