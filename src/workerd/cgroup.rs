//! Per-Instance cgroup v2 memory ceilings and OOM-kill accounting.

use std::fs::{self, File, OpenOptions};
use std::io;
use std::os::fd::AsRawFd;
use std::path::{Path, PathBuf};

use anyhow::{Context, bail};
use serde::Serialize;

/// Locate the current process's delegated cgroup v2 directory.
pub fn delegated_parent() -> anyhow::Result<PathBuf> {
    #[cfg(not(target_os = "linux"))]
    bail!(
        "limits.mode is `cgroup`, but cgroup v2 is available only on Linux; set limits.mode to `none` to run unenforced"
    );

    #[cfg(target_os = "linux")]
    {
        let root = Path::new("/sys/fs/cgroup");
        let member = current_cgroup(root)?;
        // systemd's DelegateSubgroup keeps organismd and its auxiliary
        // processes out of the domain distributing the memory controller.
        let parent = if member.file_name().is_some_and(|name| name == "organismd") {
            member.parent().unwrap().to_path_buf()
        } else {
            member.clone()
        };
        if parent == root || !parent.join("cgroup.controllers").is_file() {
            bail!("{} is not a cgroup v2 directory", parent.display());
        }
        let controllers = fs::read_to_string(parent.join("cgroup.controllers"))
            .with_context(|| format!("read controllers in {}", parent.display()))?;
        if !controllers
            .split_ascii_whitespace()
            .any(|controller| controller == "memory")
        {
            bail!(
                "delegated cgroup {} does not expose the memory controller",
                parent.display()
            );
        }
        let enabled = fs::read_to_string(parent.join("cgroup.subtree_control"))
            .with_context(|| format!("read enabled child controllers in {}", parent.display()))?;
        if !enabled
            .split_ascii_whitespace()
            .any(|controller| controller == "memory")
        {
            if parent == member {
                bail!(
                    "cgroup {} must delegate memory and run organismd in a leaf (systemd DelegateSubgroup=organismd)",
                    parent.display()
                );
            }
            fs::write(parent.join("cgroup.subtree_control"), "+memory").with_context(|| {
                format!("enable memory below delegated cgroup {}", parent.display())
            })?;
        }
        OpenOptions::new()
            .write(true)
            .open(parent.join("cgroup.procs"))
            .with_context(|| format!("delegated cgroup {} is not writable", parent.display()))?;
        // An open cgroup.procs alone does not prove we can create a child
        // or write memory.max. Refuse startup before acquiring the lease.
        let probe = format!("organism-probe-{}", std::process::id());
        drop(InstanceCgroup::create(&parent, &probe, 1)?);
        Ok(parent)
    }
}

#[cfg(target_os = "linux")]
fn current_cgroup(root: &Path) -> anyhow::Result<PathBuf> {
    let membership = fs::read_to_string("/proc/self/cgroup")
        .context("read cgroup v2 membership from /proc/self/cgroup")?;
    let path = membership
        .lines()
        .find_map(|line| line.strip_prefix("0::"))
        .context("no unified cgroup v2 membership was found")?;
    Ok(root.join(path.trim_start_matches('/')))
}

/// A workerd Instance's private cgroup. The caller supplies a writable,
/// delegated parent whose memory controller is already enabled.
pub struct InstanceCgroup {
    path: PathBuf,
    processes: File,
    oom_kill_before: u64,
}

impl InstanceCgroup {
    /// Create one child cgroup with a hard `memory.max` ceiling in MiB.
    pub fn create(parent: &Path, name: &str, ceiling_mb: u64) -> anyhow::Result<Self> {
        if !valid_name(name) {
            bail!("invalid Instance cgroup name {name:?}");
        }
        if ceiling_mb == 0 {
            bail!("Instance memory Ceiling must be greater than 0 MB");
        }
        let parent_controllers = fs::read_to_string(parent.join("cgroup.controllers"))
            .with_context(|| format!("read delegated controllers in {}", parent.display()))?;
        if !parent_controllers
            .split_ascii_whitespace()
            .any(|c| c == "memory")
        {
            bail!(
                "delegated cgroup {} does not expose the memory controller",
                parent.display()
            );
        }
        let path = parent.join(name);
        fs::create_dir(&path)
            .with_context(|| format!("create Instance cgroup {}", path.display()))?;
        let result = Self::configure(path.clone(), ceiling_mb);
        if result.is_err() {
            let _ = fs::remove_dir(&path);
        }
        result
    }

    fn configure(path: PathBuf, ceiling_mb: u64) -> anyhow::Result<Self> {
        let bytes = ceiling_mb
            .checked_mul(1024 * 1024)
            .context("Instance memory Ceiling overflows bytes")?;
        fs::write(path.join("memory.max"), bytes.to_string())
            .with_context(|| format!("set Instance memory Ceiling in {}", path.display()))?;
        // This is a single Instance, including all of its subprocesses.
        // Do not use swap to extend its physical memory Ceiling.
        if path.join("memory.swap.max").exists() {
            fs::write(path.join("memory.swap.max"), "0")?;
        }
        fs::write(path.join("memory.oom.group"), "1")?;
        let oom_kill_before = oom_kill_count(&path.join("memory.events"))?;
        let processes = OpenOptions::new()
            .write(true)
            .open(path.join("cgroup.procs"))
            .with_context(|| format!("open Instance cgroup processes in {}", path.display()))?;
        Ok(Self {
            path,
            processes,
            oom_kill_before,
        })
    }

    /// Raw cgroup.procs descriptor, kept open until the child has been spawned.
    pub fn process_fd(&self) -> i32 {
        self.processes.as_raw_fd()
    }

    /// Add the current process to the cgroup from `pre_exec`, before exec.
    /// This closure performs only a PID lookup and a write syscall.
    pub unsafe fn attach_current_process(fd: i32) -> io::Result<()> {
        let mut pid = unsafe { libc::getpid() as u32 };
        let mut buffer = [0u8; 10];
        let mut start = buffer.len();
        loop {
            start -= 1;
            buffer[start] = b'0' + (pid % 10) as u8;
            pid /= 10;
            if pid == 0 {
                break;
            }
        }
        let bytes = &buffer[start..];
        let written = unsafe { libc::write(fd, bytes.as_ptr().cast(), bytes.len()) };
        if written == bytes.len() as isize {
            Ok(())
        } else if written < 0 {
            Err(io::Error::last_os_error())
        } else {
            Err(io::Error::new(
                io::ErrorKind::WriteZero,
                "short cgroup.procs write",
            ))
        }
    }

    /// Whether this Instance's cgroup recorded a kernel OOM kill since launch.
    pub fn oom_killed(&self) -> anyhow::Result<bool> {
        Ok(oom_kill_count(&self.path.join("memory.events"))? > self.oom_kill_before)
    }

    /// SIGKILLs every process in the cgroup and its descendants, whatever
    /// process group or session it moved to. A concurrent fork can't escape.
    pub fn kill(&self) -> anyhow::Result<()> {
        let path = self.path.join("cgroup.kill");
        fs::write(&path, "1").with_context(|| format!("write {}", path.display()))
    }

    /// Whether the cgroup or a descendant still holds a live process.
    pub fn populated(&self) -> anyhow::Result<bool> {
        let path = self.path.join("cgroup.events");
        let events =
            fs::read_to_string(&path).with_context(|| format!("read {}", path.display()))?;
        Ok(events.lines().any(|line| line == "populated 1"))
    }

    pub fn path(&self) -> &Path {
        &self.path
    }
}

#[derive(Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct CgroupStats {
    memory_current_bytes: Option<u64>,
    memory_peak_bytes: Option<u64>,
    oom_kills: Option<u64>,
    cpu_usage_usec: Option<u64>,
    /// Percent of one CPU over the sampler's last window; set by the
    /// supervisor's sampler, never read from the cgroup.
    cpu_percent: Option<f64>,
}

impl CgroupStats {
    pub fn set_cpu_percent(&mut self, percent: f64) {
        self.cpu_percent = Some(percent);
    }

    /// The cgroup's cumulative CPU time, in microseconds.
    pub fn cpu_usage_usec(path: &Path) -> Option<u64> {
        fs::read_to_string(path.join("cpu.stat"))
            .ok()?
            .lines()
            .find_map(|line| line.strip_prefix("usage_usec "))?
            .parse()
            .ok()
    }

    /// The memory the cgroup takes now, in bytes.
    pub fn memory_current(path: &Path) -> Option<u64> {
        fs::read_to_string(path.join("memory.current"))
            .ok()?
            .trim()
            .parse()
            .ok()
    }

    pub fn read(path: &Path) -> Self {
        let read_number = |name| {
            fs::read_to_string(path.join(name))
                .ok()?
                .trim()
                .parse()
                .ok()
        };
        let cpu = fs::read_to_string(path.join("cpu.stat")).ok();
        Self {
            memory_current_bytes: read_number("memory.current"),
            memory_peak_bytes: read_number("memory.peak"),
            oom_kills: oom_kill_count(&path.join("memory.events")).ok(),
            cpu_usage_usec: cpu.as_deref().and_then(|cpu| {
                cpu.lines()
                    .find_map(|line| line.strip_prefix("usage_usec "))?
                    .parse()
                    .ok()
            }),
            cpu_percent: None,
        }
    }
}

impl Drop for InstanceCgroup {
    fn drop(&mut self) {
        let _ = fs::remove_dir(&self.path);
    }
}

fn oom_kill_count(path: &Path) -> anyhow::Result<u64> {
    let events = fs::read_to_string(path).with_context(|| format!("read {}", path.display()))?;
    parse_oom_kill_count(&events)
}

fn parse_oom_kill_count(events: &str) -> anyhow::Result<u64> {
    let value = events
        .lines()
        .find_map(|line| line.split_once(' ').filter(|(key, _)| *key == "oom_kill"))
        .map(|(_, value)| value)
        .context("cgroup memory.events has no oom_kill counter")?;
    value
        .parse()
        .context("parse cgroup memory.events oom_kill counter")
}

fn valid_name(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= 100
        && name
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_' | b'.'))
        && name != "."
        && name != ".."
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_the_kernel_oom_kill_counter() {
        assert_eq!(
            parse_oom_kill_count("low 1\nhigh 2\noom 3\noom_kill 4\n").unwrap(),
            4
        );
    }

    #[test]
    fn rejects_missing_or_malformed_oom_kill_counters() {
        assert!(parse_oom_kill_count("oom 1\n").is_err());
        assert!(parse_oom_kill_count("oom_kill no\n").is_err());
    }

    #[cfg(target_os = "linux")]
    #[test]
    #[ignore = "requires an isolated delegated cgroup v2 subtree"]
    fn actual_linux_cgroup_oom_kills_child_and_increments_memory_events() {
        use std::os::unix::process::ExitStatusExt as _;
        use std::process::Command;
        use std::time::{Duration, Instant};

        if let Some(expected_leaf) = std::env::var_os("ORGANISM_TEST_OOM_CHILD") {
            let leaf = current_cgroup(Path::new("/sys/fs/cgroup")).unwrap();
            assert_eq!(leaf, Path::new(&expected_leaf));
            assert_eq!(
                fs::read_to_string(leaf.join("memory.max")).unwrap().trim(),
                "67108864"
            );
            let marker = std::env::var_os("ORGANISM_TEST_OOM_MARKER").expect("probe marker path");
            let mut chunks = vec![vec![1u8; 8 * 1024 * 1024]];
            std::hint::black_box(&chunks);
            fs::write(marker, b"allocator ran").unwrap();
            for _ in 0..31 {
                chunks.push(vec![1u8; 8 * 1024 * 1024]);
                std::hint::black_box(&chunks);
            }
            panic!("allocator surpassed its cgroup Ceiling");
        }

        let parent = std::env::var_os("ORGANISM_TEST_CGROUP")
            .expect("ORGANISM_TEST_CGROUP must name an isolated delegated cgroup v2 parent");
        let delegated = delegated_parent().expect("test must run in its delegated unit");
        assert_eq!(Path::new(&parent).canonicalize().unwrap(), delegated);
        let marker = tempfile::NamedTempFile::new().unwrap();
        let cgroup = InstanceCgroup::create(
            &delegated,
            &format!("organism-oom-{}", std::process::id()),
            64,
        )
        .unwrap();
        let fd = cgroup.process_fd();
        let mut command = Command::new(std::env::current_exe().unwrap());
        command
            .args([
                "--exact",
                "workerd::cgroup::tests::actual_linux_cgroup_oom_kills_child_and_increments_memory_events",
                "--ignored",
                "--nocapture",
            ])
            .env("ORGANISM_TEST_OOM_CHILD", cgroup.path())
            .env("ORGANISM_TEST_OOM_MARKER", marker.path());
        unsafe {
            use std::os::unix::process::CommandExt as _;
            command.pre_exec(move || InstanceCgroup::attach_current_process(fd));
        }
        let mut child = command.spawn().expect("spawn cgroup OOM probe");
        let deadline = Instant::now() + Duration::from_secs(15);
        let status = loop {
            if let Some(status) = child.try_wait().unwrap() {
                break status;
            }
            if Instant::now() >= deadline {
                let _ = child.kill();
                let _ = child.wait();
                panic!("cgroup OOM probe did not terminate within 15s");
            }
            std::thread::sleep(Duration::from_millis(50));
        };
        assert_eq!(fs::read(marker.path()).unwrap(), b"allocator ran");
        assert_eq!(
            status.signal(),
            Some(libc::SIGKILL),
            "expected kernel OOM kill, got {status}"
        );
        assert!(
            cgroup.oom_killed().unwrap(),
            "memory.events did not report oom_kill"
        );
    }

    #[test]
    fn accepts_only_safe_cgroup_names() {
        assert!(valid_name("app.42"));
        assert!(!valid_name("../app"));
        assert!(!valid_name(""));
    }
}
