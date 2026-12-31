//! workerd runtime integration.

pub mod cgroup;
#[allow(
    dead_code,
    reason = "the producer seam is consumed by INFRA-446 lifecycle wiring"
)]
pub mod config;
pub mod launcher;

use std::ffi::OsString;
use std::os::unix::fs::PermissionsExt as _;
use std::path::PathBuf;
use std::process::Command;
use std::sync::LazyLock;

use anyhow::{Context, bail};

const VERSION: &str = include_str!("workerd-version").trim_ascii();
const TEST_VERSION_ENV: &str = "ORGANISM_TEST_WORKERD_VERSION";

/// The workerd release organismd runs on: the pinned one. A debug build takes
/// `ORGANISM_TEST_WORKERD_VERSION` instead, so that tests can run it on the
/// previous release. A release build ignores the variable, since it would let the
/// environment start a workerd the package was not built and tested with, and
/// change the storage layout organismd expects of each App.
pub fn version() -> &'static str {
    static SELECTED: LazyLock<String> = LazyLock::new(|| {
        selected_release(
            VERSION,
            std::env::var_os(TEST_VERSION_ENV),
            cfg!(debug_assertions),
        )
    });
    &SELECTED
}

fn selected_release(pinned: &str, test: Option<OsString>, debug: bool) -> String {
    match test {
        Some(release) if debug => release.to_string_lossy().into_owned(),
        _ => pinned.to_owned(),
    }
}

/// The layout of an App's stored data that workerd `version` needs
/// (ADR 0032), or `None` when nobody has compared that release's storage
/// format. Every bump adds its release here after comparing it
/// (`.claude/rules/workerd-version.md`). 1.20261202.1 to 1.20261227.1 keep a
/// mixed layout and are never used.
fn layout_of(version: &str) -> Option<u32> {
    let (date, patch) = version.strip_prefix("1.")?.split_once('.')?;
    if date.len() != 8 {
        return None;
    }
    match (date.parse::<u32>().ok()?, patch.parse::<u32>().ok()?) {
        release if release <= (20_261_201, 1) => Some(1),
        (20_261_229, 1) => Some(2),
        _ => None,
    }
}

fn needed_layout(version: &str) -> anyhow::Result<u32> {
    layout_of(version)
        .with_context(|| format!("organismd doesn't know the storage layout of workerd {version}"))
}

/// The layout [`version`] needs; an App in another one is not served.
/// [`check_version`] refuses the start of an organismd that has none.
pub fn layout() -> u32 {
    needed_layout(version()).expect("check_version accepted this release")
}

/// Refuses to start against a workerd other than [`version`], or one whose
/// storage layout organismd doesn't know.
pub fn check_version() -> anyhow::Result<()> {
    needed_layout(version())?;
    check_program_version("workerd", version())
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

    use super::{VERSION, check_program_version, layout_of, needed_layout, selected_release};

    #[test]
    fn only_a_debug_build_takes_the_test_release() {
        let previous = || Some("1.20261201.1".into());
        assert_eq!(
            selected_release("1.20261229.1", previous(), true),
            "1.20261201.1"
        );
        assert_eq!(
            selected_release("1.20261229.1", previous(), false),
            "1.20261229.1"
        );
        assert_eq!(selected_release("1.20261229.1", None, true), "1.20261229.1");
        // Kept as given, so that an unknown release refuses the start.
        assert_eq!(selected_release("1.20261229.1", Some("".into()), true), "");
    }

    #[test]
    fn the_pinned_release_has_a_known_layout() {
        assert!(layout_of(VERSION).is_some(), "add {VERSION} to layout_of");
    }

    #[test]
    fn only_a_listed_release_has_a_layout() {
        for older in ["1.20261121.1", "1.20261201.0", "1.20261201.1"] {
            assert_eq!(layout_of(older), Some(1), "{older}");
        }
        assert_eq!(layout_of("1.20261229.1"), Some(2));
        for unknown in [
            "1.20261201.2",
            "1.20261202.1",
            "1.20261227.1",
            "1.20261229.0",
            "1.20261229.2",
            "1.20261230.1",
            "2.20261101.1",
            "1.202611.1",
            "1.20261101",
        ] {
            assert_eq!(layout_of(unknown), None, "{unknown}");
            let error = needed_layout(unknown).unwrap_err().to_string();
            assert!(error.contains(unknown), "{error}");
        }
    }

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
        std::fs::write(&program, "#!/bin/sh\nprintf 'workerd 2026-12-29\\n'\n").unwrap();
        std::fs::set_permissions(&program, std::fs::Permissions::from_mode(0o755)).unwrap();

        assert!(check(&program, "1.20261229.1").is_ok());
    }

    #[test]
    fn refuses_a_mismatched_workerd_version() {
        let directory = tempdir().unwrap();
        let program = directory.path().join("workerd");
        std::fs::write(&program, "#!/bin/sh\nprintf 'workerd 2026-11-30\\n'\n").unwrap();
        std::fs::set_permissions(&program, std::fs::Permissions::from_mode(0o755)).unwrap();

        let error = check(&program, "1.20261229.1").unwrap_err();
        assert!(error.to_string().contains("version 2026-11-30"));
        assert!(
            error
                .to_string()
                .contains("requires release 2026-12-29 (1.20261229.1)")
        );
    }
}
