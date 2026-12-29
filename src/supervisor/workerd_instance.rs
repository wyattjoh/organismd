//! Owns a ready workerd child across the Registry write and after publication.

use std::net::SocketAddr;
use std::path::PathBuf;
use std::process::ExitStatus;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use anyhow::anyhow;
use tokio::sync::watch;
use tokio_util::sync::CancellationToken;

use super::{BackoffView, Deletion, Entry, InstanceHealth, InstanceView, Supervisor};
use crate::workerd::cgroup::CgroupStats;
use crate::workerd::launcher::{CredentialsFile, Instance, ready};

/// How often an Instance's `GET /ready` is probed.
const READY_INTERVAL: Duration = Duration::from_secs(1);
/// How often an Instance's cgroup CPU time is sampled.
const CPU_INTERVAL: Duration = Duration::from_secs(5);

/// What organismd's own samplers last saw of an Instance.
#[derive(Default)]
struct Sampled {
    /// Whether `GET /ready` has been probed at least once.
    probed: AtomicBool,
    ready: AtomicBool,
    /// Percent of one CPU over the last sample window, in thousandths.
    cpu_milli_percent: AtomicU64,
    cpu_sampled: AtomicBool,
}

pub(super) struct WorkerdInstance {
    pid: u32,
    pub(super) port: u16,
    pub(super) operator_path: PathBuf,
    /// The Instance's `aws_credentials_file`, rotated in place by rename.
    pub(super) credentials: CredentialsFile,
    cluster: SocketAddr,
    started: Instant,
    pub(super) restarts: u32,
    backoff: Mutex<Option<(Instant, Duration)>>,
    sandboxed: bool,
    stop: CancellationToken,
    pub(super) retired: CancellationToken,
    published: Arc<AtomicBool>,
    handoff: Arc<AtomicBool>,
    exit: watch::Receiver<Option<InstanceExit>>,
    cgroup: Option<PathBuf>,
    pub(super) ceiling_mb: u64,
    /// The Version of the App Config this Instance serves.
    version: String,
    sampled: Arc<Sampled>,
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
        ceiling_mb: u64,
        version: String,
        restarts: u32,
        tracked: watch::Receiver<()>,
    ) -> WorkerdInstance {
        let (exited, exit) = watch::channel(None);
        let handle = WorkerdInstance {
            pid: instance.pid().expect("the ready Instance has a pid"),
            port,
            operator_path: instance.operator_path().to_owned(),
            credentials: instance.credentials().clone(),
            cluster: instance.cluster_addr(),
            started: Instant::now(),
            restarts,
            backoff: Mutex::new(None),
            sandboxed: self.sandbox.is_some(),
            stop: CancellationToken::new(),
            retired: CancellationToken::new(),
            published: Arc::default(),
            handoff: Arc::default(),
            exit,
            cgroup: instance.cgroup().map(|group| group.path().to_path_buf()),
            ceiling_mb,
            version,
            sampled: Arc::default(),
        };
        tokio::spawn(sample(
            Arc::downgrade(self),
            handle.sampled.clone(),
            handle.published.clone(),
            instance.cluster_addr(),
            handle.cgroup.clone(),
            handle.exit.clone(),
        ));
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
            let status = match status {
                Some(status) => {
                    instance.clean_up().await;
                    status
                }
                None if published.load(Ordering::Acquire) || handoff.load(Ordering::Acquire) => {
                    instance.stop_fenced(&fence).await
                }
                None => instance.kill_for_supervision().await,
            };
            // A failed graceful handoff can also be an OOM. Sample before
            // dropping the leaf without treating its exit as a clean drain.
            let reason = instance.exit_reason();
            let cgroup = instance
                .cgroup()
                .map(|group| CgroupStats::read(group.path()));
            if let Some(reason) = reason {
                eprintln!("organismd: workerd Instance {pid} exited (reason: {reason})");
            }
            drop(instance);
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
    pub(super) fn install_workerd(
        &self,
        entry: &mut Entry,
        instance: &Arc<WorkerdInstance>,
    ) -> bool {
        if entry.deletion != Deletion::Live
            || self.refuse_while_closing().is_err()
            || self.bucket.fence().is_cancelled()
            || !instance.running()
        {
            return false;
        }
        instance.published.store(true, Ordering::Release);
        entry.workerd = Some(instance.clone());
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
        match self.exit.borrow().as_ref().map(|exit| &exit.status) {
            Some(Ok(status)) if status.success() => Ok(()),
            Some(Err(error)) => Err(anyhow!("{error}")),
            Some(Ok(status)) => Err(anyhow!("workerd exited with {status}")),
            None => Err(anyhow!("workerd handoff was not acknowledged")),
        }
    }

    pub(super) async fn exited(&self) {
        let _ = self.exit.clone().wait_for(Option::is_some).await;
    }

    /// Whether the Instance answers `GET /ready` on its cluster listener.
    pub(super) async fn answers_ready(&self) -> bool {
        matches!(ready(self.cluster).await, Ok(true))
    }

    pub(super) fn uptime(&self) -> Duration {
        self.started.elapsed()
    }

    pub(super) fn backing_off(&self, delay: Duration) {
        *self.backoff.lock().unwrap() = Some((Instant::now() + delay, delay));
    }

    /// What organismd reports of the Instance: its own `GET /ready` probe,
    /// cgroup figures and exit, never anything workerd says about itself.
    /// `health` for a caller that already holds the exit watch's guard and
    /// must not borrow it again: a second read can deadlock behind a writer.
    fn health_with(&self, running: bool) -> InstanceHealth {
        if running {
            return match (
                self.sampled.probed.load(Ordering::Acquire),
                self.sampled.ready.load(Ordering::Acquire),
            ) {
                (false, _) => InstanceHealth::Starting,
                (true, true) => InstanceHealth::Ready,
                (true, false) => InstanceHealth::NotReady,
            };
        }
        match self.backoff.lock().unwrap().is_some() {
            true => InstanceHealth::Backoff,
            false => InstanceHealth::Exited,
        }
    }

    pub(super) fn view(&self, app: &str, generation: u64) -> InstanceView {
        let exit = self.exit.borrow();
        let running = exit.is_none();
        let health = self.health_with(running);
        let mut cgroup = match exit.as_ref() {
            Some(exit) => exit.cgroup.clone(),
            None => self.cgroup.as_ref().map(|path| CgroupStats::read(path)),
        };
        if let Some(cgroup) = &mut cgroup
            && running
            && self.sampled.cpu_sampled.load(Ordering::Acquire)
        {
            let milli = self.sampled.cpu_milli_percent.load(Ordering::Acquire);
            cgroup.set_cpu_percent(milli as f64 / 1000.0);
        }
        InstanceView {
            name: generation.to_string(),
            id: format!("{app}.{generation}"),
            generation,
            pid: self.pid,
            public_port: self.port,
            running,
            ready: health == InstanceHealth::Ready,
            health,
            version: self.version.clone(),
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
            memory_mb: self.cgroup.as_ref().map(|_| self.ceiling_mb),
            cgroup,
            uptime_seconds: running.then(|| self.uptime().as_secs()),
            backoff: self.backoff.lock().unwrap().map(|(at, delay)| BackoffView {
                delay_ms: delay.as_millis() as u64,
                remaining_ms: at.saturating_duration_since(Instant::now()).as_millis() as u64,
            }),
            sandboxed: self.sandboxed,
        }
    }
}

/// Probes the Instance's `GET /ready` every second and its cgroup CPU time
/// every five, until it exits. A change in readiness wakes the status feed.
async fn sample(
    supervisor: std::sync::Weak<Supervisor>,
    sampled: Arc<Sampled>,
    published: Arc<AtomicBool>,
    cluster: SocketAddr,
    cgroup: Option<PathBuf>,
    mut exit: watch::Receiver<Option<InstanceExit>>,
) {
    let mut ready_tick = tokio::time::interval(READY_INTERVAL);
    ready_tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    let mut cpu_tick =
        tokio::time::interval_at(tokio::time::Instant::now() + CPU_INTERVAL, CPU_INTERVAL);
    cpu_tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    let mut last = cgroup
        .as_deref()
        .and_then(CgroupStats::cpu_usage_usec)
        .map(|usec| (Instant::now(), usec));
    loop {
        tokio::select! {
            _ = async { let _ = exit.wait_for(Option::is_some).await; } => return,
            _ = ready_tick.tick() => {
                let now = matches!(
                    tokio::time::timeout(READY_INTERVAL, ready(cluster)).await,
                    Ok(Ok(true))
                );
                let before = sampled.ready.swap(now, Ordering::AcqRel);
                let first = !sampled.probed.swap(true, Ordering::AcqRel);
                if (first || before != now) && published.load(Ordering::Acquire)
                    && let Some(supervisor) = supervisor.upgrade()
                {
                    supervisor.changed.notify_one();
                }
            }
            _ = cpu_tick.tick() => {
                let Some(usec) = cgroup.as_deref().and_then(CgroupStats::cpu_usage_usec) else {
                    continue;
                };
                let at = Instant::now();
                if let Some((then, before)) = last
                    && let elapsed = at.duration_since(then).as_micros() as f64
                    && elapsed > 0.0
                {
                    let percent = usec.saturating_sub(before) as f64 / elapsed * 100.0;
                    sampled.cpu_milli_percent.store((percent * 1000.0) as u64, Ordering::Release);
                    sampled.cpu_sampled.store(true, Ordering::Release);
                }
                last = Some((at, usec));
            }
        }
    }
}

impl Drop for WorkerdInstance {
    fn drop(&mut self) {
        self.stop.cancel();
    }
}

#[cfg(test)]
mod tests {
    use std::sync::mpsc;
    use std::time::Duration;

    use super::*;

    fn instance(exit: watch::Receiver<Option<InstanceExit>>) -> WorkerdInstance {
        WorkerdInstance {
            pid: 1,
            port: 1,
            operator_path: PathBuf::new(),
            credentials: CredentialsFile::at(PathBuf::new()),
            cluster: SocketAddr::from(([127, 0, 0, 1], 0)),
            started: Instant::now(),
            restarts: 0,
            backoff: Mutex::new(None),
            sandboxed: false,
            stop: CancellationToken::new(),
            retired: CancellationToken::new(),
            published: Arc::new(AtomicBool::new(false)),
            handoff: Arc::new(AtomicBool::new(false)),
            exit,
            cgroup: None,
            ceiling_mb: 0,
            version: String::new(),
            sampled: Arc::new(Sampled {
                probed: AtomicBool::new(false),
                ready: AtomicBool::new(false),
                cpu_milli_percent: AtomicU64::new(0),
                cpu_sampled: AtomicBool::new(false),
            }),
        }
    }

    fn gone() -> InstanceExit {
        InstanceExit {
            status: Err("gone".into()),
            reason: None,
            cgroup: None,
        }
    }

    #[test]
    fn health_follows_the_probe_the_exit_and_the_backoff() {
        let (exit, receiver) = watch::channel(None);
        let instance = instance(receiver);
        assert_eq!(
            instance.health_with(instance.running()),
            InstanceHealth::Starting
        );
        instance.sampled.probed.store(true, Ordering::Release);
        assert_eq!(
            instance.health_with(instance.running()),
            InstanceHealth::NotReady
        );
        instance.sampled.ready.store(true, Ordering::Release);
        assert_eq!(
            instance.health_with(instance.running()),
            InstanceHealth::Ready
        );
        instance.sampled.ready.store(false, Ordering::Release);
        assert_eq!(
            instance.health_with(instance.running()),
            InstanceHealth::NotReady
        );

        exit.send_replace(Some(gone()));
        assert_eq!(
            instance.health_with(instance.running()),
            InstanceHealth::Exited
        );
        assert_eq!(instance.view("shop", 0).health, InstanceHealth::Exited);
        instance.backing_off(Duration::from_secs(1));
        assert_eq!(
            instance.health_with(instance.running()),
            InstanceHealth::Backoff
        );
        assert_eq!(instance.view("shop", 0).health, InstanceHealth::Backoff);
    }

    /// `view` must not read the exit watch again while it holds a guard: a
    /// writer queued between the two reads would deadlock it.
    #[test]
    fn view_never_borrows_the_exit_watch_twice() {
        let (exit, receiver) = watch::channel(None);
        let instance = Arc::new(instance(receiver));
        let (done, finished) = mpsc::channel();
        let reader = instance.clone();
        std::thread::spawn(move || {
            for _ in 0..200_000 {
                reader.view("shop", 0);
            }
            let _ = done.send(());
        });
        for _ in 0..200_000 {
            exit.send_replace(None);
        }
        finished
            .recv_timeout(Duration::from_secs(30))
            .expect("view deadlocked against the exit watch's writer");
    }
}
