//! What ends an import early: Ctrl-C, SIGTERM and a terminal that closes.

use std::cell::Cell;
use std::fmt;
use std::future::pending;
use std::pin::pin;

use tokio::signal::unix::{Signal, SignalKind, signal};

/// The signals that stop an import, which end the process no longer.
pub(super) struct Signals<'a> {
    interrupt: Signal,
    terminate: Signal,
    /// None under nohup, whose process is to outlive its terminal.
    hangup: Option<Signal>,
    /// The exit code for the last signal that came, if one has.
    stopped: &'a Cell<Option<i32>>,
}

impl<'a> Signals<'a> {
    pub fn new(stopped: &'a Cell<Option<i32>>) -> std::io::Result<Self> {
        Ok(Self {
            interrupt: signal(SignalKind::interrupt())?,
            terminate: signal(SignalKind::terminate())?,
            hangup: (!ignores_hangup())
                .then(|| signal(SignalKind::hangup()))
                .transpose()?,
            stopped,
        })
    }

    pub async fn next(&mut self) {
        // A terminal that closes may send it twice, so it never ends a cleanup.
        let first = self.stopped.get().is_none();
        let hangup = async {
            match &mut self.hangup {
                Some(hangup) if first => hangup.recv().await,
                _ => pending().await,
            }
        };
        let signal = tokio::select! {
            _ = self.interrupt.recv() => libc::SIGINT,
            _ = self.terminate.recv() => libc::SIGTERM,
            _ = hangup => libc::SIGHUP,
        };
        // As a shell reports a process that the signal ended.
        self.stopped.set(Some(128 + signal));
    }

    /// Sees `work` through the first signal, when `told` is called. Another
    /// ends it, without an answer.
    pub async fn outlast<T>(
        &mut self,
        work: impl Future<Output = T>,
        told: impl FnOnce(),
    ) -> Option<T> {
        let mut work = pin!(work);
        tokio::select! {
            biased;
            done = &mut work => return Some(done),
            () = self.next() => told(),
        }
        tokio::select! {
            biased;
            done = &mut work => Some(done),
            () = self.next() => None,
        }
    }
}

/// Whether the process was started with SIGHUP ignored.
fn ignores_hangup() -> bool {
    // SAFETY: sigaction only writes what it is given, for which zeros are valid.
    unsafe {
        let mut action: libc::sigaction = std::mem::zeroed();
        libc::sigaction(libc::SIGHUP, std::ptr::null(), &mut action) == 0
            && action.sa_sigaction == libc::SIG_IGN
    }
}

/// The error of an import that a signal stopped.
#[derive(Debug)]
pub(super) struct Stopped {
    pub code: i32,
    pub message: String,
}

impl fmt::Display for Stopped {
    fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
        f.write_str(&self.message)
    }
}

impl std::error::Error for Stopped {}
