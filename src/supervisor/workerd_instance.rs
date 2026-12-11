//! Owns a ready workerd child across the Registry write and after publication.

use std::process::ExitStatus;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Instant;

use tokio::sync::watch;
use tokio_util::sync::CancellationToken;

use super::{NodeView, Supervisor};
use crate::workerd::launcher::Instance;

pub(super) struct WorkerdInstance {
    pid: u32,
    pub(super) port: u16,
    started: Instant,
    sandboxed: bool,
    stop: CancellationToken,
    published: Arc<AtomicBool>,
    exit: watch::Receiver<Option<Result<ExitStatus, String>>>,
}

impl Supervisor {
    /// The caller holds a subscription from before the launch began. The child
    /// keeps its own until reaped, even when the Commit is still writing or
    /// repairing the Registry record.
    pub(super) fn own_workerd(
        self: &Arc<Self>,
        mut instance: Instance,
        port: u16,
        tracked: watch::Receiver<()>,
    ) -> WorkerdInstance {
        let (exited, exit) = watch::channel(None);
        let handle = WorkerdInstance {
            pid: instance.pid().expect("the ready Instance has a pid"),
            port,
            started: Instant::now(),
            sandboxed: self.sandbox.is_some(),
            stop: CancellationToken::new(),
            published: Arc::default(),
            exit,
        };
        let stop = handle.stop.clone();
        let published = handle.published.clone();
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
            let status = match status {
                Some(status) => {
                    drop(instance);
                    status
                }
                None if published.load(Ordering::Acquire) => instance.stop_fenced(&fence).await,
                None => instance.kill().await,
            };
            exited.send_replace(Some(status.map_err(|error| format!("{error:#}"))));
            refresh(supervisor.upgrade(), &published);
            drop(tracked);
        });
        handle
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
    /// Mark it eligible for graceful drain. Called only as the Commit installs
    /// the handle under the same apps lock that shuts down admissions.
    pub(super) fn publish(&self) {
        self.published.store(true, Ordering::Release);
    }

    pub(super) fn running(&self) -> bool {
        self.exit.borrow().is_none()
    }

    /// Wait until the child and its listeners have gone. An unpublished child
    /// is killed, never drained.
    pub(super) async fn stop(&self) {
        self.stop.cancel();
        let _ = self.exit.clone().wait_for(Option::is_some).await;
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
                .and_then(|result| result.as_ref().ok()?.code()),
            error: exit.as_ref().and_then(|result| match result {
                Err(error) => Some(error.clone()),
                Ok(status) if !status.success() => Some(format!("workerd exited with {status}")),
                Ok(_) => None,
            }),
            restarts: 0,
            memory_mb: None,
            placement_weight: None,
            uptime_seconds: running.then(|| self.started.elapsed().as_secs()),
            backoff: None,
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
