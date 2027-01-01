//! What ends an import early: Ctrl-C and SIGTERM.

use std::cell::Cell;
use std::fmt;
use std::pin::pin;

use tokio::signal::unix::{Signal, SignalKind, signal};

/// The signals that stop an import, which end the process no longer.
pub(super) struct Signals<'a> {
    interrupt: Signal,
    terminate: Signal,
    /// The exit code for the last signal that came, if one has.
    stopped: &'a Cell<Option<i32>>,
}

impl<'a> Signals<'a> {
    pub fn new(stopped: &'a Cell<Option<i32>>) -> std::io::Result<Self> {
        Ok(Self {
            interrupt: signal(SignalKind::interrupt())?,
            terminate: signal(SignalKind::terminate())?,
            stopped,
        })
    }

    pub async fn next(&mut self) {
        let signal = tokio::select! {
            _ = self.interrupt.recv() => libc::SIGINT,
            _ = self.terminate.recv() => libc::SIGTERM,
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
