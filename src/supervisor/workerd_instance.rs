//! Owns a ready workerd child across the Registry write and after publication.

use std::path::PathBuf;
use std::process::ExitStatus;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use anyhow::anyhow;
use tokio::sync::watch;
use tokio_util::sync::CancellationToken;

use super::{BackoffView, Deletion, Entry, NodeView, Supervisor};
use crate::workerd::cgroup::CgroupStats;
use crate::workerd::launcher::Instance;

pub(super) struct WorkerdInstance {
    pid: u32,
    pub(super) port: u16,
    pub(super) operator_path: PathBuf,
    started: Instant,
    pub(super) restarts: u32,
    backoff: Mutex<Option<(Instant, Duration)>>,
    sandboxed: bool,
    stop: CancellationToken,
    pub(super) retired: CancellationToken,
    published: Arc<AtomicBool>,
    handoff: Arc<AtomicBool>,
    exit: watch::Receiver<Option<InstanceExit>>,
    cgroup: Option<(PathBuf, u64)>,
}

struct InstanceExit {
    status: Result<ExitStatus, String>,
    reason: Option<&'static str>,
    cgroup: Option<CgroupStats>,
}

impl Supervisor {
    /// The caller holds a subscription from before the launch began. The child
    /// keeps its own until reaped, even when the Commit is still writing or
    /// repairing the Registry record.
    pub(super) fn own_workerd(
        self: &Arc<Self>,
        mut instance: Instance,
        port: u16,
        restarts: u32,
        tracked: watch::Receiver<()>,
    ) -> WorkerdInstance {
        let (exited, exit) = watch::channel(None);
        let handle = WorkerdInstance {
            pid: instance.pid().expect("the ready Instance has a pid"),
            port,
            operator_path: instance.operator_path().to_owned(),
            started: Instant::now(),
            restarts,
            backoff: Mutex::new(None),
            sandboxed: self.sandbox.is_some(),
            stop: CancellationToken::new(),
            retired: CancellationToken::new(),
            published: Arc::default(),
            handoff: Arc::default(),
            exit,
            cgroup: instance
                .cgroup()
                .map(|group| (group.path().to_path_buf(), group.ceiling_mb())),
        };
        let pid = handle.pid;
        let stop = handle.stop.clone();
        let published = handle.published.clone();
        let handoff = handle.handoff.clone();
        let fence = self.bucket.fence().clone();
        let closing = self.cleanup_stop.clone();
        let supervisor = Arc::downgrade(self);
        tokio::spawn(async move {
            let status = tokio::select! {
                biased;
                _ = fence.cancelled() => None,
                _ = closing.cancelled() => None,
                _ = stop.cancelled() => None,
                status = instance.wait() => Some(status),
            };
            let mut reason = None;
            let mut cgroup = None;
            let status = match status {
                Some(status) => {
                    if status.is_ok() {
                        reason = instance.exit_reason();
                        cgroup = instance
                            .cgroup()
                            .map(|group| CgroupStats::read(group.path()));
                    }
                    if let Some(reason) = reason {
                        eprintln!("organismd: workerd Instance {pid} exited (reason: {reason})");
                    }
                    drop(instance);
                    status
                }
                None if published.load(Ordering::Acquire) || handoff.load(Ordering::Acquire) => {
                    instance.stop_fenced(&fence).await
                }
                None => instance.kill().await,
            };
            exited.send_replace(Some(InstanceExit {
                status: status.map_err(|error| format!("{error:#}")),
                reason,
                cgroup,
            }));
            refresh(supervisor.upgrade(), &published);
            drop(tracked);
        });
        handle
    }

    /// Install just the running handle, under the Apps lock, after the
    /// caller has settled its Registry fields.
    pub(super) fn install_workerd(&self, entry: &mut Entry, node: &Arc<WorkerdInstance>) -> bool {
        if entry.deletion != Deletion::Live
            || self.refuse_while_closing().is_err()
            || self.bucket.fence().is_cancelled()
            || !node.running()
        {
            return false;
        }
        node.published.store(true, Ordering::Release);
        entry.workerd = Some(node.clone());
        entry.start_error = None;
        true
    }
}

fn refresh(supervisor: Option<Arc<Supervisor>>, published: &AtomicBool) {
    if published.load(Ordering::Acquire)
        && let Some(supervisor) = supervisor
        && supervisor.refuse_while_closing().is_ok()
        && !supervisor.bucket.fence().is_cancelled()
    {
        supervisor.changed.notify_one();
        supervisor.publish_services();
    }
}

impl WorkerdInstance {
    pub(super) fn running(&self) -> bool {
        self.exit.borrow().is_none()
    }

    /// The unpublished candidate is about to start writing D1 state. Drain
    /// on an orderly refusal so every acknowledged write can hand off.
    pub(super) fn require_handoff(&self) {
        self.handoff.store(true, Ordering::Release);
    }

    /// Wait until the child and its listeners have gone.
    pub(super) async fn stop(&self) {
        self.stop.cancel();
        self.exited().await;
    }

    /// Migrations need a successful handoff, not just a reaped predecessor.
    pub(super) async fn finish_handoff(&self) -> anyhow::Result<()> {
        self.stop().await;
        match self.exit.borrow().as_ref() {
            Some(Ok(status)) if status.success() => Ok(()),
            Some(Err(error)) => Err(anyhow!("{error}")),
            Some(Ok(status)) => Err(anyhow!("workerd exited with {status}")),
            None => Err(anyhow!("workerd handoff was not acknowledged")),
        }
    }

    pub(super) async fn exited(&self) {
        let _ = self.exit.clone().wait_for(Option::is_some).await;
    }

    pub(super) fn uptime(&self) -> Duration {
        self.started.elapsed()
    }

    pub(super) fn backing_off(&self, delay: Duration) {
        *self.backoff.lock().unwrap() = Some((Instant::now() + delay, delay));
    }

    pub(super) fn view(&self, app: &str, generation: u64) -> NodeView {
        let exit = self.exit.borrow();
        let running = exit.is_none();
        NodeView {
            name: generation.to_string(),
            id: format!("{app}.{generation}"),
            generation,
            pid: self.pid,
            public_port: self.port,
            internal_port: None,
            running,
            healthy: running,
            exit_code: exit
                .as_ref()
                .and_then(|exit| exit.status.as_ref().ok()?.code()),
            exit_reason: exit.as_ref().and_then(|exit| exit.reason),
            error: exit.as_ref().and_then(|exit| match &exit.status {
                Err(error) => Some(error.clone()),
                Ok(status) if !status.success() => Some(format!("workerd exited with {status}")),
                Ok(_) => None,
            }),
            restarts: self.restarts,
            memory_mb: self.cgroup.as_ref().map(|(_, ceiling)| *ceiling),
            placement_weight: None,
            cgroup: match exit.as_ref() {
                Some(exit) => exit.cgroup.clone(),
                None => self
                    .cgroup
                    .as_ref()
                    .map(|(path, _)| CgroupStats::read(path)),
            },
            uptime_seconds: running.then(|| self.uptime().as_secs()),
            backoff: self.backoff.lock().unwrap().map(|(at, delay)| BackoffView {
                delay_ms: delay.as_millis() as u64,
                remaining_ms: at.saturating_duration_since(Instant::now()).as_millis() as u64,
            }),
            sandboxed: self.sandboxed,
            celld: None,
        }
    }
}

impl Drop for WorkerdInstance {
    fn drop(&mut self) {
        self.stop.cancel();
    }
}
