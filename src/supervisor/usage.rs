//! Measures what each App stores (ORG-311): the bytes listed under its
//! Prefix, in the bucket the App lives in.
//!
//! One task measures one App at a time, each first within a twelfth of
//! [`INTERVAL`] of the start (or of its creation, or of its first Commit when
//! it has a bucket of its own) and then about every [`INTERVAL`], the Apps'
//! turns spread over both; a failed first turn is repeated after a twelfth. It
//! takes the `apps` lock only to list the Apps and to record a figure, never
//! while it lists a Prefix. A figure lives in the App's entry, so it goes with
//! the incarnation it was measured of, and none is stored: after a restart
//! each is unknown until its first turn.

use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::Duration;

use serde::Serialize;
use tokio::time::Instant;

use super::{Deletion, Supervisor};
use crate::lease::now_ms;
use crate::metrics::saver::phase;

/// How often an App's storage use is measured.
const INTERVAL: Duration = Duration::from_secs(60 * 60);
/// How long one page of a listing may take.
const PAGE_TIMEOUT: Duration = Duration::from_secs(30);

/// What an App stored when it was last measured.
#[derive(Clone, Copy, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct StorageUse {
    pub bytes: u64,
    /// In Unix milliseconds.
    pub measured_at: u64,
}

/// [`INTERVAL`]. A debug build takes `ORGANISM_TEST_STORAGE_USE_MS` instead,
/// for tests that can't wait that long.
fn interval() -> Duration {
    let test = cfg!(debug_assertions)
        .then(|| std::env::var("ORGANISM_TEST_STORAGE_USE_MS").ok())
        .flatten();
    let test = test.and_then(|millis| millis.parse().ok());
    test.map_or(INTERVAL, Duration::from_millis)
}

impl Supervisor {
    /// Measures Apps in turn until organismd stops or loses the Bucket lease.
    pub(super) fn spawn_storage_use(self: &Arc<Self>) {
        let supervisor = self.clone();
        let stop = self.cleanup_stop.clone();
        let fence = self.registry.fence().clone();
        tokio::spawn(async move {
            tokio::select! {
                () = stop.cancelled() => {}
                () = fence.cancelled() => {}
                () = supervisor.measure_storage_use(interval()) => {}
            }
        });
    }

    async fn measure_storage_use(&self, interval: Duration) {
        let began = Instant::now();
        let every = interval.as_millis().max(1);
        // The App's next turn after now.
        let next = |name: &str| {
            let phase = phase(name, interval).as_millis();
            let turns = (began.elapsed().as_millis() + every - phase) / every;
            let at = u64::try_from(turns * every + phase).unwrap_or(u64::MAX);
            began + Duration::from_millis(at)
        };
        let pause = (interval / 100).clamp(Duration::from_millis(10), Duration::from_secs(1));
        // A first turn comes sooner, spread over a twelfth of the interval.
        let soon = interval / 12;
        let first = |name: &str| Instant::now() + phase(name, soon);
        let credentials = self.storage.credentials();
        // Each live App incarnation's next turn.
        let mut due = BTreeMap::<(String, u64), Instant>::new();
        loop {
            let live: Vec<(String, u64)> = (self.apps.lock().unwrap().iter())
                .filter(|(name, entry)| {
                    // A bucket of the App's own is made at its first Commit.
                    let stored = entry.deployed.is_some() || credentials.bucket(name).is_none();
                    entry.deletion == Deletion::Live && stored
                })
                .map(|(name, entry)| (name.clone(), entry.created))
                .collect();
            due = (live.into_iter())
                .map(|app| {
                    let at = due.get(&app).copied().unwrap_or_else(|| first(&app.0));
                    (app, at)
                })
                .collect();
            let now = Instant::now();
            // The longest overdue first, so a slow one starves none.
            let turn = (due.iter())
                .filter(|(_, at)| **at <= now)
                .min_by_key(|(_, at)| **at)
                .map(|(app, _)| app.clone());
            let Some(app) = turn else {
                tokio::time::sleep(pause).await;
                continue;
            };
            // One that stays unknown is tried again sooner than one with a figure.
            let known = self.measure(&app.0, app.1).await;
            let at = if known {
                next(&app.0)
            } else {
                Instant::now() + soon
            };
            due.insert(app, at);
        }
    }

    /// Records what App `name`, incarnation `created`, stores now, and
    /// answers whether it has a figure. A failure leaves the last one.
    async fn measure(&self, name: &str, created: u64) -> bool {
        let measured = async {
            let bucket = (self.storage.credentials()).prefix_bucket(name, &self.bucket)?;
            bucket.bytes_under(name, PAGE_TIMEOUT).await
        };
        let measured = measured.await;
        if let Err(error) = &measured {
            eprintln!("organismd: could not measure App {name}'s storage use: {error:#}");
        }
        let mut apps = self.apps.lock().unwrap();
        let Some(entry) = apps.get_mut(name).filter(|entry| entry.created == created) else {
            return false;
        };
        if let Ok(bytes) = measured {
            let measured_at = now_ms();
            entry.storage_use = Some(StorageUse { bytes, measured_at });
        }
        entry.storage_use.is_some()
    }
}
