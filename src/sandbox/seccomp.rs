//! The seccomp filter that keeps an Instance to the sockets and connects
//! Landlock's TCP rules cover.
//!
//! Landlock checks TCP binds and connects on plain TCP sockets only, while an
//! MPTCP or SMC socket also reaches an ordinary TCP listener. So the filter
//! gives an Instance no internet socket but TCP and UDP, and no `io_uring`,
//! which opens sockets without the `socket` syscall the filter sees.
//!
//! It also refuses `MSG_FASTOPEN`, which connects a TCP socket as it sends:
//! Landlock checks that only from Linux 7.2, newer than organismd requires.
//! `TCP_FASTOPEN_CONNECT` needs no refusal, since it goes through `connect`.

use std::io;

/// Filters the calling thread's syscalls, and those of everything it later
/// starts. Off Linux it fails with [`io::ErrorKind::Unsupported`].
///
/// The thread must have set `PR_SET_NO_NEW_PRIVS`. It makes one syscall and
/// allocates nothing, even on error, so it is async-signal-safe and fit for a
/// forked child's `pre_exec`.
pub fn restrict_sockets() -> io::Result<()> {
    sys::restrict_sockets()
}

#[cfg(target_os = "linux")]
mod sys {
    use std::io;
    use std::mem::offset_of;

    use libc::{seccomp_data, sock_filter};

    /// The architecture whose syscall numbers the filter names (`AUDIT_ARCH_*`
    /// in `linux/audit.h`).
    #[cfg(target_arch = "x86_64")]
    const ARCH: u32 = 0xc000_003e;
    #[cfg(target_arch = "aarch64")]
    const ARCH: u32 = 0xc000_00b7;

    /// x86-64's x32 calls carry this bit in their number; no other call's
    /// number is as large.
    const X32_SYSCALL_BIT: u32 = 0x4000_0000;
    /// `AF_SMC` in `linux/socket.h`, which libc leaves out.
    const AF_SMC: u32 = 43;
    /// The bits of `socket`'s type that aren't `SOCK_CLOEXEC` or
    /// `SOCK_NONBLOCK`.
    const SOCK_TYPE_MASK: u32 = 0xf;

    const LOAD: u32 = libc::BPF_LD | libc::BPF_W | libc::BPF_ABS;
    const EQUAL: u32 = libc::BPF_JMP | libc::BPF_JEQ | libc::BPF_K;
    const ANY_BIT: u32 = libc::BPF_JMP | libc::BPF_JSET | libc::BPF_K;
    const AT_LEAST: u32 = libc::BPF_JMP | libc::BPF_JGE | libc::BPF_K;
    const AND: u32 = libc::BPF_ALU | libc::BPF_AND | libc::BPF_K;
    const RETURN: u32 = libc::BPF_RET | libc::BPF_K;

    const fn step(code: u32, k: u32) -> sock_filter {
        sock_filter {
            code: code as u16,
            jt: 0,
            jf: 0,
            k,
        }
    }

    const fn load(offset: usize) -> sock_filter {
        step(LOAD, offset as u32)
    }

    /// The low half of a syscall's argument, all the kernel reads of an `int`
    /// (both architectures are little-endian).
    const fn load_arg(index: usize) -> sock_filter {
        load(offset_of!(seccomp_data, args) + index * size_of::<u64>())
    }

    /// Skips `yes` instructions when `test` holds for `k`, else `no`.
    const fn jump(test: u32, k: u32, yes: u8, no: u8) -> sock_filter {
        sock_filter {
            code: test as u16,
            jt: yes,
            jf: no,
            k,
        }
    }

    const fn refuse(errno: i32) -> sock_filter {
        step(RETURN, libc::SECCOMP_RET_ERRNO | errno as u32)
    }

    /// Jumps count the instructions to skip; the comments number them.
    /// A refused socket or send fails with `EACCES`, as a port Landlock denies
    /// does.
    static FILTER: [sock_filter; 28] = [
        // 0: a call by another architecture's numbers is refused whole (27).
        load(offset_of!(seccomp_data, arch)),
        jump(EQUAL, ARCH, 0, 25),
        load(offset_of!(seccomp_data, nr)),
        jump(AT_LEAST, X32_SYSCALL_BIT, 23, 0),
        jump(EQUAL, libc::SYS_io_uring_setup as u32, 22, 0),
        // 5: any other call but `socket` (13) and the sends that take flags is
        // allowed (26).
        jump(EQUAL, libc::SYS_socket as u32, 7, 0),
        jump(EQUAL, libc::SYS_sendmsg as u32, 4, 0),
        jump(EQUAL, libc::SYS_sendto as u32, 1, 0),
        jump(EQUAL, libc::SYS_sendmmsg as u32, 0, 17),
        // 9: the flags of `sendto` and `sendmmsg`.
        load_arg(3),
        jump(ANY_BIT, libc::MSG_FASTOPEN as u32, 14, 15),
        // 11: the flags of `sendmsg`.
        load_arg(2),
        jump(ANY_BIT, libc::MSG_FASTOPEN as u32, 12, 13),
        // 13: SMC's own family is refused (25); the others but the internet's
        // are allowed (26).
        load_arg(0),
        jump(EQUAL, AF_SMC, 10, 0),
        jump(EQUAL, libc::AF_INET as u32, 1, 0),
        jump(EQUAL, libc::AF_INET6 as u32, 0, 9),
        // 17: only streams and datagrams, whose default protocols are TCP and
        // UDP; a SOCK_SEQPACKET's is SCTP.
        load_arg(1),
        step(AND, SOCK_TYPE_MASK),
        jump(EQUAL, libc::SOCK_STREAM as u32, 1, 0),
        jump(EQUAL, libc::SOCK_DGRAM as u32, 0, 4),
        // 21: the default protocol, TCP or UDP.
        load_arg(2),
        jump(EQUAL, libc::IPPROTO_IP as u32, 3, 0),
        jump(EQUAL, libc::IPPROTO_TCP as u32, 2, 0),
        jump(EQUAL, libc::IPPROTO_UDP as u32, 1, 0),
        // 25
        refuse(libc::EACCES),
        // 26
        step(RETURN, libc::SECCOMP_RET_ALLOW),
        // 27
        refuse(libc::EPERM),
    ];

    pub(super) fn restrict_sockets() -> io::Result<()> {
        let program = libc::sock_fprog {
            len: FILTER.len() as u16,
            // The kernel only reads it.
            filter: FILTER.as_ptr().cast_mut(),
        };
        // SAFETY: `program` points to a static filter of `len` instructions,
        // which the kernel copies.
        let set = unsafe {
            libc::prctl(
                libc::PR_SET_SECCOMP,
                libc::SECCOMP_MODE_FILTER,
                &raw const program,
            )
        };
        if set != 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(())
    }
}

#[cfg(not(target_os = "linux"))]
mod sys {
    use std::io;

    pub(super) fn restrict_sockets() -> io::Result<()> {
        Err(io::ErrorKind::Unsupported.into())
    }
}
