//! What the host reports about another process: Linux reads /proc, macOS asks
//! `ps` and the kernel's `KERN_PROCARGS2` sysctl, and signals it.

/// Sends `signal` (such as `libc::SIGKILL`) to the process, ignoring a
/// process that is already gone.
pub fn signal(pid: u32, signal: libc::c_int) {
    // SAFETY: kill has no memory-safety preconditions.
    unsafe {
        libc::kill(pid as libc::pid_t, signal);
    }
}

/// The process's state letter (`Z` for a zombie), or `None` once it is gone.
pub fn process_state(pid: u32) -> Option<char> {
    #[cfg(target_os = "linux")]
    {
        // The state follows the parenthesized command name.
        let stat = std::fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
        stat.rsplit_once(") ")?.1.chars().next()
    }
    #[cfg(target_os = "macos")]
    {
        let ps = ps(&["-o", "stat=", "-p", &pid.to_string()])?;
        ps.trim().chars().next()
    }
}

/// Whether a process with this pid still exists (and isn't a zombie).
pub fn process_alive(pid: u32) -> bool {
    process_state(pid).is_some_and(|state| state != 'Z')
}

/// The process's arguments, its program name first.
pub fn process_args(pid: u32) -> Option<Vec<String>> {
    #[cfg(target_os = "linux")]
    {
        nul_separated(&std::fs::read(format!("/proc/{pid}/cmdline")).ok()?)
    }
    #[cfg(target_os = "macos")]
    {
        procargs(pid).map(|(args, _)| args)
    }
}

/// The process's environment as `KEY=value` entries.
pub fn process_environ(pid: u32) -> Option<Vec<String>> {
    #[cfg(target_os = "linux")]
    {
        nul_separated(&std::fs::read(format!("/proc/{pid}/environ")).ok()?)
    }
    #[cfg(target_os = "macos")]
    {
        procargs(pid).map(|(_, environ)| environ)
    }
}

/// Whether the process set `PR_SET_NO_NEW_PRIVS`, which only Linux has.
pub fn process_no_new_privs(pid: u32) -> Option<bool> {
    #[cfg(target_os = "linux")]
    {
        let status = std::fs::read_to_string(format!("/proc/{pid}/status")).ok()?;
        let value = status
            .lines()
            .find_map(|line| line.strip_prefix("NoNewPrivs:"))?;
        Some(value.trim() == "1")
    }
    #[cfg(not(target_os = "linux"))]
    {
        let _ = pid;
        None
    }
}

/// The process's soft and hard limits on open files, which only Linux tells.
pub fn process_open_files(pid: u32) -> Option<(u64, u64)> {
    #[cfg(target_os = "linux")]
    {
        let limits = std::fs::read_to_string(format!("/proc/{pid}/limits")).ok()?;
        let mut values = limits
            .lines()
            .find_map(|line| line.strip_prefix("Max open files"))?
            .split_whitespace();
        Some((values.next()?.parse().ok()?, values.next()?.parse().ok()?))
    }
    #[cfg(not(target_os = "linux"))]
    {
        let _ = pid;
        None
    }
}

/// The cgroup v2 directory the process runs in, which only Linux has.
pub fn process_cgroup(pid: u32) -> Option<std::path::PathBuf> {
    #[cfg(target_os = "linux")]
    {
        let membership = std::fs::read_to_string(format!("/proc/{pid}/cgroup")).ok()?;
        let path = membership
            .lines()
            .find_map(|line| line.strip_prefix("0::/"))?;
        Some(std::path::Path::new("/sys/fs/cgroup").join(path))
    }
    #[cfg(not(target_os = "linux"))]
    {
        let _ = pid;
        None
    }
}

/// The most memory the process has held at once since it started, in bytes.
pub fn process_peak_memory(pid: u32) -> Option<u64> {
    #[cfg(target_os = "linux")]
    {
        let status = std::fs::read_to_string(format!("/proc/{pid}/status")).ok()?;
        let peak = status
            .lines()
            .find_map(|line| line.strip_prefix("VmHWM:"))?;
        let kib: u64 = peak.trim().strip_suffix(" kB")?.parse().ok()?;
        Some(kib * 1024)
    }
    #[cfg(target_os = "macos")]
    {
        let mut usage = std::mem::MaybeUninit::<libc::rusage_info_v4>::zeroed();
        // SAFETY: the flavor asks for the `rusage_info_v4` the buffer holds,
        // for which all zeroes is a valid value.
        let usage = unsafe {
            let read = libc::proc_pid_rusage(
                pid as libc::c_int,
                libc::RUSAGE_INFO_V4,
                usage.as_mut_ptr().cast(),
            );
            if read != 0 {
                return None;
            }
            usage.assume_init()
        };
        Some(usage.ri_lifetime_max_phys_footprint)
    }
}

/// The pids of `parent`'s living children.
pub fn child_pids(parent: u32) -> Vec<u32> {
    #[cfg(target_os = "linux")]
    {
        std::fs::read_dir("/proc")
            .into_iter()
            .flatten()
            .filter_map(|entry| entry.ok()?.file_name().to_str()?.parse().ok())
            .filter(|&pid: &u32| {
                let ppid = |stat: String| stat.rsplit_once(") ")?.1.split(' ').nth(1)?.parse().ok();
                std::fs::read_to_string(format!("/proc/{pid}/stat"))
                    .ok()
                    .and_then(ppid)
                    == Some(parent)
            })
            .collect()
    }
    #[cfg(target_os = "macos")]
    {
        ps(&["-A", "-o", "pid=,ppid="])
            .unwrap_or_default()
            .lines()
            .filter_map(|line| {
                let mut fields = line.split_whitespace();
                let pid = fields.next()?.parse().ok()?;
                let ppid: u32 = fields.next()?.parse().ok()?;
                (ppid == parent).then_some(pid)
            })
            .collect()
    }
}

#[cfg(target_os = "linux")]
fn nul_separated(bytes: &[u8]) -> Option<Vec<String>> {
    if bytes.is_empty() {
        return Some(Vec::new());
    }
    Some(
        bytes
            .strip_suffix(&[0])
            .unwrap_or(bytes)
            .split(|&byte| byte == 0)
            .map(|entry| String::from_utf8_lossy(entry).into_owned())
            .collect(),
    )
}

#[cfg(target_os = "macos")]
fn ps(args: &[&str]) -> Option<String> {
    let output = std::process::Command::new("ps").args(args).output().ok()?;
    String::from_utf8(output.stdout).ok()
}

/// A process's arguments and environment from `KERN_PROCARGS2`: its `argc`,
/// its executable path padded with NULs, then its NUL-terminated arguments
/// and environment entries.
#[cfg(target_os = "macos")]
fn procargs(pid: u32) -> Option<(Vec<String>, Vec<String>)> {
    let mut mib = [libc::CTL_KERN, libc::KERN_PROCARGS2, pid as libc::c_int];
    let mut size: libc::size_t = 0;
    // SAFETY: a null buffer asks only for the size.
    let sized = unsafe {
        libc::sysctl(
            mib.as_mut_ptr(),
            3,
            std::ptr::null_mut(),
            &mut size,
            std::ptr::null_mut(),
            0,
        )
    };
    if sized != 0 {
        return None;
    }
    let mut buffer = vec![0u8; size];
    // SAFETY: the buffer holds `size` bytes.
    let read = unsafe {
        libc::sysctl(
            mib.as_mut_ptr(),
            3,
            buffer.as_mut_ptr().cast(),
            &mut size,
            std::ptr::null_mut(),
            0,
        )
    };
    if read != 0 || size < 4 {
        return None;
    }
    buffer.truncate(size);
    let argc = i32::from_ne_bytes(buffer[..4].try_into().ok()?) as usize;
    let mut entries = buffer[4..]
        .split(|&byte| byte == 0)
        // The executable path, then the NULs padding it.
        .skip(1)
        .skip_while(|entry| entry.is_empty())
        .map(|entry| String::from_utf8_lossy(entry).into_owned());
    let args: Vec<String> = entries.by_ref().take(argc).collect();
    let environ = entries.take_while(|entry| !entry.is_empty()).collect();
    Some((args, environ))
}
