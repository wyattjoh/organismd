//! Running a celld command in a process group of its own, so everything it
//! starts (such as `celld deploy`'s docker or podman pulls, builds and
//! saves) goes with it when organismd gives up on it.
//!
//! A process group's id is its leader's pid, which the kernel can hand out
//! again once the leader is reaped and the group is empty. So the leader is
//! never reaped while the group may still be signalled: its exit is watched
//! through a pidfd, which doesn't reap, and it is reaped only after the
//! group is signalled or the run is known to be over.

use std::io;
use std::os::fd::{FromRawFd as _, OwnedFd};
use std::process::{Output, Stdio};
use std::time::Duration;

use anyhow::Context;
use tokio::io::unix::AsyncFd;
use tokio::io::{AsyncRead, AsyncReadExt as _};
use tokio::process::{Child, Command};

/// A running group leader. Until disarmed, dropping it SIGKILLs the whole
/// group first and only then lets the leader go to be killed and reaped.
struct Leader {
    /// Dropped after [`Drop::drop`] runs; `kill_on_drop` then kills the
    /// leader and has tokio reap it.
    child: Option<Child>,
    pgid: libc::pid_t,
    armed: bool,
}

impl Leader {
    /// Stops guarding the group and reaps the leader.
    async fn finish(mut self) -> io::Result<std::process::ExitStatus> {
        self.armed = false;
        let mut child = self.child.take().expect("the leader is still held");
        child.wait().await
    }
}

impl Drop for Leader {
    fn drop(&mut self) {
        if self.armed {
            // SAFETY: kill has no memory-safety preconditions. The leader is
            // not reaped yet (its Child drops after this), so its pid, and
            // with it the group id, can't have been handed out again.
            unsafe {
                libc::kill(-self.pgid, libc::SIGKILL);
            }
        }
    }
}

/// A pidfd for `pid`, readable once the process exits, without reaping it.
#[cfg(target_os = "linux")]
fn exit_watch(pid: libc::pid_t) -> io::Result<Option<AsyncFd<OwnedFd>>> {
    // SAFETY: pidfd_open takes a pid and flags and returns a new fd or -1.
    let fd = unsafe { libc::syscall(libc::SYS_pidfd_open, pid, 0) };
    if fd < 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: the fd was just opened and nothing else owns it. The OwnedFd
    // keeps it open, and always returns it, for the AsyncFd's lifetime.
    unsafe { AsyncFd::register(OwnedFd::from_raw_fd(fd as i32)) }
        .map(Some)
        .map_err(io::Error::from)
}

/// A kqueue watching `pid` for NOTE_EXIT, readable once the process exits,
/// without reaping it; `None` when it already has.
#[cfg(target_os = "macos")]
fn exit_watch(pid: libc::pid_t) -> io::Result<Option<AsyncFd<OwnedFd>>> {
    // SAFETY: kqueue takes no arguments and returns a new fd or -1.
    let fd = unsafe { libc::kqueue() };
    if fd < 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: the fd was just opened and nothing else owns it.
    let queue = unsafe { OwnedFd::from_raw_fd(fd) };
    let change = libc::kevent {
        ident: pid as libc::uintptr_t,
        filter: libc::EVFILT_PROC,
        flags: libc::EV_ADD,
        fflags: libc::NOTE_EXIT,
        data: 0,
        udata: std::ptr::null_mut(),
    };
    // SAFETY: one valid change in, no event buffer out.
    let added = unsafe { libc::kevent(fd, &change, 1, std::ptr::null_mut(), 0, std::ptr::null()) };
    if added < 0 {
        let error = io::Error::last_os_error();
        // The leader isn't reaped yet, so ESRCH means it is already a
        // zombie, which kqueue no longer watches.
        if error.raw_os_error() == Some(libc::ESRCH) {
            return Ok(None);
        }
        return Err(error);
    }
    // A kqueue is only ever readable; registering it for writes is EINVAL.
    // SAFETY: `queue` owns the kqueue fd, keeping it open, and always
    // returning it, for the AsyncFd's lifetime.
    unsafe { AsyncFd::register_with_interest(queue, tokio::io::Interest::READABLE) }
        .map(Some)
        .map_err(io::Error::from)
}

async fn read_all(stream: Option<impl AsyncRead + Unpin>) -> io::Result<Vec<u8>> {
    let mut bytes = Vec::new();
    if let Some(mut stream) = stream {
        stream.read_to_end(&mut bytes).await?;
    }
    Ok(bytes)
}

/// Runs `command`, which [`super::supervise`] already put in a process
/// group of its own, and collects its output, or `None` once `timeout`
/// passes. The run is over once the leader has exited and its output is
/// closed, which a descendant holding the pipes delays. When the run times
/// out, fails, or this future is dropped before it finishes (such as by
/// `lease::guard`), the whole group is killed before the leader is reaped.
pub async fn output(mut command: Command, timeout: Duration) -> anyhow::Result<Option<Output>> {
    command
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);
    let mut child = command.spawn()?;
    let pid = child
        .id()
        .context("the process exited before it was tracked")? as libc::pid_t;
    let (stdout, stderr) = (child.stdout.take(), child.stderr.take());
    let leader = Leader {
        child: Some(child),
        pgid: pid,
        armed: true,
    };
    let exit = exit_watch(pid).context("watch the process")?;
    let run = async {
        let exited = async {
            if let Some(exit) = &exit {
                exit.readable().await?.retain_ready();
            }
            io::Result::Ok(())
        };
        tokio::try_join!(read_all(stdout), read_all(stderr), exited)
    };
    let (stdout, stderr, ()) = match tokio::time::timeout(timeout, run).await {
        Ok(ran) => ran.context("collect the output")?,
        Err(_) => return Ok(None),
    };
    let status = leader.finish().await.context("reap the process")?;
    Ok(Some(Output {
        status,
        stdout,
        stderr,
    }))
}

#[cfg(test)]
mod tests {
    use std::path::Path;
    use std::time::Instant;

    use super::*;

    fn shell(script: &str) -> Command {
        let mut command = Command::new("sh");
        command.args(["-c", script]).process_group(0);
        command
    }

    /// A shell that starts a background `sleep`, records its pid, and waits
    /// on it, as celld waits on an engine CLI.
    fn hanging(pid_file: &Path) -> Command {
        shell(&format!(
            "sleep 600 & echo $! > {}; wait",
            pid_file.display()
        ))
    }

    /// A shell that records its own pid and a background `sleep`'s, then
    /// exits at once, leaving the `sleep` holding its output open.
    fn leaving(pid_file: &Path) -> Command {
        shell(&format!("sleep 600 & echo $$ $! > {}", pid_file.display()))
    }

    async fn recorded_pids(pid_file: &Path, count: usize) -> Vec<libc::pid_t> {
        let deadline = Instant::now() + Duration::from_secs(10);
        loop {
            let pids: Vec<libc::pid_t> = std::fs::read_to_string(pid_file)
                .unwrap_or_default()
                .split_whitespace()
                .filter_map(|pid| pid.parse().ok())
                .collect();
            if pids.len() == count {
                return pids;
            }
            assert!(Instant::now() < deadline, "the processes never started");
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    }

    /// The process's state letter, or `None` once it is reaped.
    fn state(pid: libc::pid_t) -> Option<char> {
        #[cfg(target_os = "linux")]
        {
            let stat = std::fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
            stat.rsplit_once(") ")?.1.chars().next()
        }
        #[cfg(target_os = "macos")]
        {
            let ps = std::process::Command::new("ps")
                .args(["-o", "stat=", "-p", &pid.to_string()])
                .output()
                .ok()?;
            String::from_utf8(ps.stdout).ok()?.trim().chars().next()
        }
    }

    async fn wait_for(what: &str, mut done: impl FnMut() -> bool) {
        let deadline = Instant::now() + Duration::from_secs(10);
        while !done() {
            assert!(Instant::now() < deadline, "{what}");
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    }

    /// Waits until `pid` is gone, or only a zombie awaiting its new parent.
    async fn assert_dies(pid: libc::pid_t) {
        wait_for(&format!("descendant {pid} survived"), || {
            matches!(state(pid), None | Some('Z' | 'X'))
        })
        .await;
    }

    #[tokio::test]
    async fn a_timeout_kills_every_descendant() {
        let dir = tempfile::TempDir::new().unwrap();
        let pid_file = dir.path().join("pid");
        let output = output(hanging(&pid_file), Duration::from_millis(500))
            .await
            .unwrap();
        assert!(output.is_none());
        assert_dies(recorded_pids(&pid_file, 1).await[0]).await;
    }

    #[tokio::test]
    async fn dropping_the_run_kills_every_descendant() {
        let dir = tempfile::TempDir::new().unwrap();
        let pid_file = dir.path().join("pid");
        let run = output(hanging(&pid_file), Duration::from_secs(600));
        let pid = tokio::select! {
            _ = run => panic!("the run finished"),
            pids = recorded_pids(&pid_file, 1) => pids[0],
        };
        assert_dies(pid).await;
    }

    /// The leader exits first and a descendant keeps its output open: the
    /// leader stays an unreaped zombie, holding the group's id, until the
    /// group is killed, and only then is it reaped.
    #[tokio::test]
    async fn an_exited_leader_stays_unreaped_until_its_group_is_killed() {
        let dir = tempfile::TempDir::new().unwrap();
        let pid_file = dir.path().join("pid");
        let mut run = Box::pin(output(leaving(&pid_file), Duration::from_secs(600)));
        let pids = tokio::select! {
            _ = &mut run => panic!("the run finished while its output was open"),
            pids = recorded_pids(&pid_file, 2) => pids,
        };
        let (leader, sleep) = (pids[0], pids[1]);
        // Keep the run going a while after the leader exits: it must not reap it.
        let polled = tokio::time::timeout(Duration::from_millis(500), &mut run).await;
        assert!(
            polled.is_err(),
            "the run finished while its output was open"
        );
        assert_eq!(state(leader), Some('Z'), "the leader was reaped early");
        assert_eq!(state(sleep), Some('S'));
        drop(run);
        assert_dies(sleep).await;
        wait_for("the leader was never reaped", || state(leader).is_none()).await;
    }

    #[tokio::test]
    async fn an_exited_leaders_timeout_kills_the_survivors() {
        let dir = tempfile::TempDir::new().unwrap();
        let pid_file = dir.path().join("pid");
        let output = output(leaving(&pid_file), Duration::from_millis(500))
            .await
            .unwrap();
        assert!(output.is_none());
        let pids = recorded_pids(&pid_file, 2).await;
        assert_dies(pids[1]).await;
        wait_for("the leader was never reaped", || state(pids[0]).is_none()).await;
    }

    #[tokio::test]
    async fn a_finished_run_keeps_its_status_and_output() {
        let run = output(
            shell("echo out; echo err >&2; exit 7"),
            Duration::from_secs(10),
        );
        let output = run.await.unwrap().unwrap();
        assert_eq!(output.status.code(), Some(7));
        assert_eq!(output.stdout, b"out\n");
        assert_eq!(output.stderr, b"err\n");
    }
}
