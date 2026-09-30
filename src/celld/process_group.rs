//! Running a celld command in a process group of its own, so everything it
//! starts (such as `celld deploy`'s docker or podman pulls, builds and
//! saves) goes with it when organismd gives up on it.

use std::process::{Output, Stdio};
use std::time::Duration;

use anyhow::Context;
use tokio::process::Command;

/// SIGKILLs a process group when dropped, unless released first.
struct Group(Option<libc::pid_t>);

impl Group {
    fn release(mut self) {
        self.0 = None;
    }
}

impl Drop for Group {
    fn drop(&mut self) {
        if let Some(pgid) = self.0 {
            // SAFETY: kill has no memory-safety preconditions. The group's
            // leader is not yet reaped while this runs (its Child is dropped
            // after, and kill_on_drop reaps it), so the id still names it.
            unsafe {
                libc::kill(-pgid, libc::SIGKILL);
            }
        }
    }
}

/// Runs `command`, which [`super::supervise`] already put in a process
/// group of its own, and collects its output, or `None` once `timeout`
/// passes. When the run times out, or this future is dropped before it
/// finishes (such as by `lease::guard`), the whole group is killed.
pub async fn output(mut command: Command, timeout: Duration) -> anyhow::Result<Option<Output>> {
    command
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);
    let child = command.spawn()?;
    let pgid = child
        .id()
        .context("the process exited before it was tracked")?;
    let group = Group(Some(pgid as libc::pid_t));
    match tokio::time::timeout(timeout, child.wait_with_output()).await {
        Ok(output) => {
            group.release();
            Ok(Some(output?))
        }
        Err(_) => {
            drop(group);
            Ok(None)
        }
    }
}

#[cfg(test)]
mod tests {
    use std::path::Path;
    use std::time::Instant;

    use super::*;

    /// A shell that starts a background `sleep`, records its pid, and waits
    /// on it, as celld waits on an engine CLI.
    fn hanging(pid_file: &Path) -> Command {
        let mut command = Command::new("sh");
        command
            .arg("-c")
            .arg(format!(
                "sleep 600 & echo $! > {}; wait",
                pid_file.display()
            ))
            .process_group(0);
        command
    }

    async fn recorded_pid(pid_file: &Path) -> libc::pid_t {
        let deadline = Instant::now() + Duration::from_secs(10);
        loop {
            if let Some(pid) = std::fs::read_to_string(pid_file)
                .ok()
                .and_then(|text| text.trim().parse().ok())
            {
                return pid;
            }
            assert!(Instant::now() < deadline, "the descendant never started");
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    }

    /// Whether `pid` is gone or only a zombie awaiting its new parent.
    async fn assert_dies(pid: libc::pid_t) {
        let deadline = Instant::now() + Duration::from_secs(10);
        loop {
            let stat = std::fs::read_to_string(format!("/proc/{pid}/stat")).unwrap_or_default();
            let state = stat
                .rsplit_once(") ")
                .and_then(|(_, rest)| rest.chars().next());
            if matches!(state, None | Some('Z' | 'X')) {
                return;
            }
            assert!(Instant::now() < deadline, "descendant {pid} survived");
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    }

    #[tokio::test]
    async fn a_timeout_kills_every_descendant() {
        let dir = tempfile::TempDir::new().unwrap();
        let pid_file = dir.path().join("pid");
        let output = output(hanging(&pid_file), Duration::from_millis(500))
            .await
            .unwrap();
        assert!(output.is_none());
        assert_dies(recorded_pid(&pid_file).await).await;
    }

    #[tokio::test]
    async fn dropping_the_run_kills_every_descendant() {
        let dir = tempfile::TempDir::new().unwrap();
        let pid_file = dir.path().join("pid");
        let run = output(hanging(&pid_file), Duration::from_secs(600));
        let pid = tokio::select! {
            _ = run => panic!("the run finished"),
            pid = recorded_pid(&pid_file) => pid,
        };
        assert_dies(pid).await;
    }

    #[tokio::test]
    async fn a_finished_run_returns_its_output() {
        let mut command = Command::new("sh");
        command
            .args(["-c", "echo out; echo err >&2"])
            .process_group(0);
        let output = output(command, Duration::from_secs(10))
            .await
            .unwrap()
            .unwrap();
        assert!(output.status.success());
        assert_eq!(output.stdout, b"out\n");
        assert_eq!(output.stderr, b"err\n");
    }
}
