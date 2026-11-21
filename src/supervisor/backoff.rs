//! When a Node that exited on its own starts again, following celld's exit
//! codes: a crash waits out an exponential backoff, a fenced Node (exit 3)
//! waits out its lease lifetime, and a credential re-exec (exit 75) starts
//! again almost at once; neither of those counts as a crash.

use std::time::Duration;

use crate::celld::{EXIT_FENCED, EXIT_REEXEC};

const FIRST_DELAY: Duration = Duration::from_secs(1);
const MAX_DELAY: Duration = Duration::from_secs(60);
/// A Node that ran this long before it exited was stable, so its next crash
/// starts the backoff over.
const STABLE_UPTIME: Duration = Duration::from_secs(60);
/// The fixed pause before restarting a re-exec exit, so a Node that exits
/// that way at once doesn't restart in a tight loop.
const REEXEC_DELAY: Duration = Duration::from_millis(250);
/// celld's Node lease lifetime, in milliseconds, which an App's env may set.
const TTL_ENV: &str = "CELLD_TTL_MS";
/// celld's default for [`TTL_ENV`].
const DEFAULT_TTL: Duration = Duration::from_millis(10_000);

/// One Node place's backoff, carried from each Node to its replacement.
pub struct Backoff {
    next: Duration,
}

impl Default for Backoff {
    fn default() -> Self {
        Self { next: FIRST_DELAY }
    }
}

impl Backoff {
    /// How long to wait before starting again something that exited with
    /// `code` (`None` for a signal) after running for `uptime`; a fenced
    /// exit waits celld's default lease lifetime.
    pub fn delay(&mut self, code: Option<i32>, uptime: Duration) -> Duration {
        self.node_delay(code, uptime, &[])
    }

    /// [`Backoff::delay`] for a Node started with `env`: a fenced Node
    /// waits at least one lease lifetime (its `CELLD_TTL_MS`, else celld's
    /// 10 s), as celld's supervisor contract (`docs/guarantees.md`) asks,
    /// so the lease it held has expired before it starts again.
    pub fn node_delay(
        &mut self,
        code: Option<i32>,
        uptime: Duration,
        env: &[(String, String)],
    ) -> Duration {
        if uptime >= STABLE_UPTIME {
            self.next = FIRST_DELAY;
        }
        match code {
            Some(EXIT_FENCED) => return lease_ttl(env),
            Some(EXIT_REEXEC) => return REEXEC_DELAY,
            _ => {}
        }
        let delay = self.next;
        self.next = (self.next * 2).min(MAX_DELAY);
        delay
    }
}

/// The lease lifetime of a Node started with `env`: its `CELLD_TTL_MS`
/// when that is a positive count of milliseconds, as celld reads it, else
/// celld's default (celld refuses to start on any other value).
fn lease_ttl(env: &[(String, String)]) -> Duration {
    env.iter()
        .rev()
        .find(|(key, _)| key == TTL_ENV)
        .and_then(|(_, value)| value.trim().parse::<u64>().ok())
        .filter(|ms| *ms > 0)
        .map_or(DEFAULT_TTL, Duration::from_millis)
}

#[cfg(test)]
mod tests {
    use super::*;

    const BRIEF: Duration = Duration::from_secs(5);

    fn env(ttl: &str) -> Vec<(String, String)> {
        vec![(TTL_ENV.to_string(), ttl.to_string())]
    }

    #[test]
    fn doubles_from_one_second_to_a_minute() {
        let mut backoff = Backoff::default();
        let delays: Vec<u64> = (0..9)
            .map(|_| backoff.delay(Some(1), BRIEF).as_secs())
            .collect();
        assert_eq!(delays, [1, 2, 4, 8, 16, 32, 60, 60, 60]);
    }

    #[test]
    fn resets_after_stable_uptime() {
        let mut backoff = Backoff::default();
        for _ in 0..4 {
            backoff.delay(None, BRIEF);
        }
        assert_eq!(backoff.delay(None, STABLE_UPTIME), FIRST_DELAY);
        assert_eq!(backoff.delay(None, BRIEF), FIRST_DELAY * 2);
    }

    #[test]
    fn fenced_exit_waits_ten_seconds_by_default() {
        let mut backoff = Backoff::default();
        for uptime in [Duration::ZERO, Duration::from_millis(100), BRIEF] {
            assert_eq!(
                backoff.node_delay(Some(EXIT_FENCED), uptime, &[]),
                Duration::from_secs(10)
            );
            assert_eq!(
                backoff.delay(Some(EXIT_FENCED), uptime),
                Duration::from_secs(10)
            );
        }
    }

    #[test]
    fn fenced_exit_waits_the_apps_lease_lifetime() {
        let mut backoff = Backoff::default();
        assert_eq!(
            backoff.node_delay(Some(EXIT_FENCED), BRIEF, &env("30000")),
            Duration::from_secs(30)
        );
        assert_eq!(
            backoff.node_delay(Some(EXIT_FENCED), BRIEF, &env("2500")),
            Duration::from_millis(2500)
        );
        // Values celld would refuse fall back to its default.
        for ttl in ["0", "-5", "ten", ""] {
            assert_eq!(
                backoff.node_delay(Some(EXIT_FENCED), BRIEF, &env(ttl)),
                DEFAULT_TTL,
                "CELLD_TTL_MS={ttl:?}"
            );
        }
    }

    #[test]
    fn reexec_exit_waits_250ms_whatever_the_lease() {
        let mut backoff = Backoff::default();
        for uptime in [Duration::ZERO, BRIEF] {
            assert_eq!(
                backoff.node_delay(Some(EXIT_REEXEC), uptime, &env("30000")),
                Duration::from_millis(250)
            );
        }
    }

    #[test]
    fn fenced_and_reexec_exits_do_not_count_as_crashes() {
        let mut backoff = Backoff::default();
        backoff.delay(Some(1), BRIEF);
        for code in [EXIT_FENCED, EXIT_REEXEC] {
            backoff.node_delay(Some(code), BRIEF, &env("30000"));
        }
        assert_eq!(backoff.delay(Some(1), BRIEF), FIRST_DELAY * 2);
        assert_eq!(backoff.delay(None, BRIEF), FIRST_DELAY * 4);
    }
}
