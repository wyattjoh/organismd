//! When something that exited on its own starts again: an exponential
//! backoff, reset once it ran stably.

use std::time::Duration;

const FIRST_DELAY: Duration = Duration::from_secs(1);
const MAX_DELAY: Duration = Duration::from_secs(60);
/// A process that ran this long before it exited was stable, so its next
/// crash starts the backoff over.
const STABLE_UPTIME: Duration = Duration::from_secs(60);

/// One process place's backoff, carried from each process to its replacement.
pub struct Backoff {
    next: Duration,
}

impl Default for Backoff {
    fn default() -> Self {
        Self { next: FIRST_DELAY }
    }
}

impl Backoff {
    /// How long to wait before starting again something that exited after
    /// running for `uptime`.
    pub fn delay(&mut self, uptime: Duration) -> Duration {
        if uptime >= STABLE_UPTIME {
            self.next = FIRST_DELAY;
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
        let delays: Vec<u64> = (0..9).map(|_| backoff.delay(BRIEF).as_secs()).collect();
        assert_eq!(delays, [1, 2, 4, 8, 16, 32, 60, 60, 60]);
    }

    #[test]
    fn resets_after_stable_uptime() {
        let mut backoff = Backoff::default();
        for _ in 0..4 {
            backoff.delay(BRIEF);
        }
        assert_eq!(backoff.delay(STABLE_UPTIME), FIRST_DELAY);
        assert_eq!(backoff.delay(BRIEF), FIRST_DELAY * 2);
    }
}
