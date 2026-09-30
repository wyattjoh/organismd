//! When a Node that exited on its own starts again, following celld's exit
//! codes: a crash waits out an exponential backoff, a fenced Node (exit 3)
//! and a credential re-exec (exit 75) start again at once.

use std::time::Duration;

use crate::celld::{EXIT_FENCED, EXIT_REEXEC};

const FIRST_DELAY: Duration = Duration::from_secs(1);
const MAX_DELAY: Duration = Duration::from_secs(60);
/// A Node that ran this long before it exited was stable, so its next crash
/// starts the backoff over.
const STABLE_UPTIME: Duration = Duration::from_secs(60);
/// A fenced or re-exec exit this soon after starting counts as a crash, so a
/// Node that can never start doesn't restart in a tight loop.
const MIN_UPTIME: Duration = Duration::from_secs(1);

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
    /// How long to wait before starting a Node that exited with `code`
    /// (`None` for a signal) after running for `uptime`.
    pub fn delay(&mut self, code: Option<i32>, uptime: Duration) -> Duration {
        if uptime >= STABLE_UPTIME {
            self.next = FIRST_DELAY;
        }
        if matches!(code, Some(EXIT_FENCED | EXIT_REEXEC)) && uptime >= MIN_UPTIME {
            return Duration::ZERO;
        }
        let delay = self.next;
        self.next = (self.next * 2).min(MAX_DELAY);
        delay
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const BRIEF: Duration = Duration::from_secs(5);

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
    fn fenced_and_reexec_exits_restart_at_once_without_counting() {
        let mut backoff = Backoff::default();
        backoff.delay(Some(1), BRIEF);
        assert_eq!(backoff.delay(Some(EXIT_FENCED), BRIEF), Duration::ZERO);
        assert_eq!(backoff.delay(Some(EXIT_REEXEC), BRIEF), Duration::ZERO);
        assert_eq!(backoff.delay(Some(1), BRIEF), FIRST_DELAY * 2);
    }

    #[test]
    fn an_instant_fenced_exit_counts_as_a_crash() {
        let mut backoff = Backoff::default();
        assert_eq!(
            backoff.delay(Some(EXIT_FENCED), Duration::from_millis(100)),
            FIRST_DELAY
        );
    }
}
