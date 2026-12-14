//! One latest-value feed for every API subscriber. App changes wake it at
//! once; each Instance's cgroup figures are re-read every 5 s while anyone is watching.

use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::time::Duration;

use tokio::sync::watch;

use super::Supervisor;

impl Supervisor {
    /// Subscribes before requesting a fresh snapshot, so changes during
    /// collection cannot be lost. Slow readers skip superseded snapshots.
    pub fn subscribe_events(self: &Arc<Self>) -> watch::Receiver<Option<Arc<str>>> {
        let receiver = self.events.subscribe();
        if !self.events_started.swap(true, Ordering::SeqCst) {
            let supervisor = Arc::downgrade(self);
            let events = self.events.clone();
            let changed = self.changed.clone();
            let stop = self.cleanup_stop.clone();
            tokio::spawn(async move {
                loop {
                    if events.receiver_count() == 0 {
                        tokio::select! {
                            _ = changed.notified() => {}
                            _ = stop.cancelled() => return,
                        }
                        continue;
                    }
                    let Some(supervisor) = supervisor.upgrade() else {
                        return;
                    };
                    let status = tokio::select! {
                        status = supervisor.status() => status,
                        _ = stop.cancelled() => return,
                    };
                    let mut line = serde_json::to_string(&status).expect("status serializes");
                    line.push('\n');
                    events.send_replace(Some(Arc::from(line)));
                    drop(supervisor);
                    tokio::select! {
                        _ = changed.notified() => {}
                        _ = tokio::time::sleep(Duration::from_secs(5)) => {}
                        _ = events.closed() => {}
                        _ = stop.cancelled() => return,
                    }
                }
            });
        }
        self.changed.notify_one();
        receiver
    }
}
