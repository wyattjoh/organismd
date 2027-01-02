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

use super::outbound::Filter;
use super::{BackoffView, Deletion, Entry, InstanceHealth, InstanceView, Supervisor};
use crate::metrics::{Metrics, Source};
use crate::workerd::cgroup::CgroupStats;
use crate::workerd::launcher::{CredentialsFile, Instance, ready};

/// How often an Instance's `GET /ready` is probed.
const READY_INTERVAL: Duration = Duration::from_secs(1);
/// How often an Instance's cgroup CPU time is sampled.
const CPU_INTERVAL: Duration = Duration::from_secs(5);
/// How long after an Instance dies without handing off its objects no other
/// can claim them: workerd's 20 s ownership lease, and the 4 s of clock skew
/// it allows for.
pub(super) const OWNERSHIP_LEASE: Duration = Duration::from_secs(24);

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
    /// Its address listeners' ports, each with its Worker's script, in address
    /// order.
    pub(super) addresses: Vec<(String, u16)>,
    pub(super) operator_path: PathBuf,
    /// The App's storage credentials as its R2 proxy reads them, rotated in
    /// place by rename.
    pub(super) credentials: CredentialsFile,
    cluster: SocketAddr,
    started: Instant,
    pub(super) restarts: u32,
    backoff: Mutex<Option<(Instant, Duration)>>,
    sandboxed: bool,
    stop: CancellationToken,
    /// Cancelled once a published Instance has failed its readiness probe
    /// for the Supervisor's `unready_restart`: it is killed, not drained.
    unready: CancellationToken,
    pub(super) retired: CancellationToken,
    published: Arc<AtomicBool>,
    handoff: Arc<AtomicBool>,
    /// When the last leases an earlier Instance of the App died holding lapse.
    inherited_leases: Mutex<Option<Instant>>,
    exit: watch::Receiver<Option<InstanceExit>>,
    cgroup: Option<PathBuf>,
    pub(super) ceiling_mb: u64,
    /// The Version of the App Config this Instance serves.
    version: String,
    sampled: Arc<Sampled>,
    /// Whether it has a socket for its spans: none was asked for, or none
    /// could be bound.
    pub(super) recorded: bool,
    /// The App's Outbound filter, which this Instance keeps running.
    filter: Option<Arc<Filter>>,
}

/// The ports an Instance takes requests on.
#[derive(Clone, Debug)]
pub(super) struct InstancePorts {
    pub public: u16,
    /// Its address listeners', each with its Worker's script, in address
    /// order.
    pub addresses: Vec<(String, u16)>,
}

struct InstanceExit {
    at: Instant,
    status: Result<ExitStatus, String>,
    /// Whether the process is known to be gone, however it ended.
    reaped: bool,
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
        ports: InstancePorts,
        ceiling_mb: u64,
        source: Source,
        restarts: u32,
        tracked: watch::Receiver<()>,
    ) -> WorkerdInstance {
        let (exited, exit) = watch::channel(None);
        let handle = WorkerdInstance {
            pid: instance.pid().expect("the ready Instance has a pid"),
            port: ports.public,
            addresses: ports.addresses,
            operator_path: instance.operator_path().to_owned(),
            credentials: instance.credentials().clone(),
            cluster: instance.cluster_addr(),
            started: Instant::now(),
            restarts,
            backoff: Mutex::new(None),
            sandboxed: self.sandbox.is_some(),
            stop: CancellationToken::new(),
            unready: CancellationToken::new(),
            retired: CancellationToken::new(),
            published: Arc::default(),
            handoff: Arc::default(),
            inherited_leases: Mutex::default(),
            exit,
            cgroup: instance.cgroup().map(|group| group.path().to_path_buf()),
            ceiling_mb,
            version: source.version.clone(),
            sampled: Arc::default(),
            recorded: instance.recorded(),
            filter: None,
        };
        tokio::spawn(sample(
            Arc::downgrade(self),
            handle.sampled.clone(),
            handle.published.clone(),
            instance.cluster_addr(),
            Sampling {
                cgroup: handle.cgroup.clone(),
                metrics: self.metrics.clone(),
                source,
                ceiling_mb,
            },
            handle.exit.clone(),
            (self.unready_restart, handle.unready.clone()),
        ));
        let pid = handle.pid;
        let stop = handle.stop.clone();
        let unready = handle.unready.clone();
        let unready_after = self.unready_restart;
        let published = handle.published.clone();
        let handoff = handle.handoff.clone();
        let fence = self.bucket.fence().clone();
        let closing = self.cleanup_stop.clone();
        let supervisor = Arc::downgrade(self);
        tokio::spawn(async move {
            let mut hung = false;
            let status = tokio::select! {
                biased;
                _ = fence.cancelled() => None,
                _ = closing.cancelled() => None,
                _ = stop.cancelled() => None,
                // A hung Instance (a Worker's endless loop: workerd enforces
                // no CPU limit) can't drain, so don't wait for SIGTERM.
                _ = unready.cancelled() => {
                    hung = true;
                    eprintln!(
                        "organismd: workerd Instance {pid} failed its readiness probe for {}s; killing it",
                        unready_after.as_secs()
                    );
                    Some(instance.kill_for_supervision().await)
                }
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
            let reason = instance.exit_reason().or(hung.then_some("unready"));
            let cgroup = instance
                .cgroup()
                .map(|group| CgroupStats::read(group.path()));
            if let Some(reason) = reason {
                eprintln!("organismd: workerd Instance {pid} exited (reason: {reason})");
            }
            let reaped = instance.reaped();
            drop(instance);
            exited.send_replace(Some(InstanceExit {
                at: Instant::now(),
                reaped,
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
    /// Keeps `filter` running for as long as the Instance is held.
    pub(super) fn with_filter(mut self, filter: Option<Arc<Filter>>) -> Self {
        self.filter = filter;
        self
    }

    /// Stops the Instance, then the filter, as its App's last.
    pub(super) async fn stop_for_good(&self) {
        self.stop().await;
        if let Some(filter) = &self.filter {
            filter.stop().await;
        }
    }

    /// Every port ingress may proxy to.
    pub(super) fn ingress_ports(&self) -> Vec<u16> {
        [self.port]
            .into_iter()
            .chain(self.addresses.iter().map(|(_, port)| *port))
            .collect()
    }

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

    /// Stops the Instance and answers when migrations may write to its
    /// databases: at once (`None`) after a clean handoff, or once the leases
    /// it died holding lapse. A killed Instance loses no acknowledged write:
    /// workerd acknowledges one only when the bucket has it, and the next
    /// owner's epoch fences whatever arrives late (ADR 0030). Fails unless
    /// the process is known to be gone.
    pub(super) async fn finish_handoff(&self) -> anyhow::Result<Option<Instant>> {
        self.stop().await;
        match self.exit.borrow().as_ref() {
            Some(exit) if exit.reaped => {}
            Some(InstanceExit {
                status: Err(error), ..
            }) => return Err(anyhow!("{error}")),
            _ => return Err(anyhow!("workerd's exit was not confirmed")),
        }
        Ok(self.leases_lapse())
    }

    /// Takes over the wait for the leases `previous`, another Instance of
    /// the App, died holding, for whichever Instance comes next.
    pub(super) fn inherit_leases(&self, previous: &WorkerdInstance) {
        let lapse = previous.leases_lapse();
        let mut inherited = self.inherited_leases.lock().unwrap();
        *inherited = lapse.max(*inherited);
    }

    /// When the leases this Instance, or one before it, died holding lapse.
    fn leases_lapse(&self) -> Option<Instant> {
        let exit = self.exit.borrow();
        let own = exit
            .as_ref()
            .filter(|exit| !matches!(&exit.status, Ok(status) if status.success()))
            .map(|exit| exit.at + OWNERSHIP_LEASE);
        own.max(*self.inherited_leases.lock().unwrap())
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

/// What [`sample`] reads an Instance's CPU and memory from, and keeps them as.
struct Sampling {
    /// None under `limits.mode` `none`, where nothing is sampled.
    cgroup: Option<PathBuf>,
    metrics: Metrics,
    source: Source,
    ceiling_mb: u64,
}

/// Probes the Instance's `GET /ready` every second and its cgroup CPU time
/// every five, until it exits. A change in readiness wakes the status feed.
/// Each CPU sample is kept in `metrics` with the memory the cgroup takes then.
/// A published Instance that fails every probe for `unready_after` is
/// hung: cancel `unready` so its owner kills it and supervision restarts it.
async fn sample(
    supervisor: std::sync::Weak<Supervisor>,
    sampled: Arc<Sampled>,
    published: Arc<AtomicBool>,
    cluster: SocketAddr,
    Sampling {
        cgroup,
        metrics,
        source,
        ceiling_mb,
    }: Sampling,
    mut exit: watch::Receiver<Option<InstanceExit>>,
    (unready_after, unready): (Duration, CancellationToken),
) {
    let mut unready_since = None;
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
                if hung(&mut unready_since, now, published.load(Ordering::Acquire), unready_after) {
                    unready.cancel();
                }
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
                    let milli = (percent * 1000.0) as u64;
                    sampled.cpu_milli_percent.store(milli, Ordering::Release);
                    sampled.cpu_sampled.store(true, Ordering::Release);
                    if let Some(memory) = cgroup.as_deref().and_then(CgroupStats::memory_current) {
                        metrics.sample(&source, ceiling_mb, milli, memory);
                    }
                }
                last = Some((at, usec));
            }
        }
    }
}

/// Whether an Instance unready since `since` has been unready too long.
/// Only a published Instance counts: a candidate's readiness has its own
/// deadline, `rollTimeoutSeconds`.
fn hung(since: &mut Option<Instant>, ready: bool, published: bool, after: Duration) -> bool {
    if ready || !published {
        *since = None;
        return false;
    }
    since.get_or_insert_with(Instant::now).elapsed() >= after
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
            recorded: true,
            pid: 1,
            port: 1,
            addresses: Vec::new(),
            operator_path: PathBuf::new(),
            credentials: CredentialsFile::at(PathBuf::new()),
            cluster: SocketAddr::from(([127, 0, 0, 1], 0)),
            started: Instant::now(),
            restarts: 0,
            backoff: Mutex::new(None),
            sandboxed: false,
            stop: CancellationToken::new(),
            unready: CancellationToken::new(),
            retired: CancellationToken::new(),
            published: Arc::new(AtomicBool::new(false)),
            handoff: Arc::new(AtomicBool::new(false)),
            inherited_leases: Mutex::default(),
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
            filter: None,
        }
    }

    /// An App that is to be recorded, whose running Instance has no socket.
    #[tokio::test]
    async fn an_instance_with_no_export_socket_is_said_to_be_unrecorded() {
        use crate::supervisor::port_tests::{apps, supervisor};

        let (supervisor, first) = supervisor();
        let (_running, exit) = watch::channel(None);
        let mut apps = apps(&[("shop", first)]);
        let mut unrecorded = instance(exit);
        unrecorded.recorded = false;
        apps.get_mut("shop").unwrap().workerd = Some(Arc::new(unrecorded));
        *supervisor.apps.lock().unwrap() = apps;

        let metrics = supervisor.metrics_for("shop", &crate::access::Principal::Admin);
        let metrics = metrics.unwrap_or_else(|error| panic!("{}", error.message()));
        let range = crate::supervisor::metrics::Range::parse("24h").unwrap();
        let Ok((body, ())) = metrics.body(range, None, ()).await else {
            panic!("no answer");
        };
        let body: serde_json::Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(body["recording"], true, "{body}");
        assert_eq!(body["unrecorded"], true, "{body}");
    }

    fn gone() -> InstanceExit {
        InstanceExit {
            at: Instant::now(),
            status: Err("gone".into()),
            reaped: true,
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

    #[test]
    fn only_a_published_instance_unready_for_the_whole_window_is_hung() {
        let after = Duration::from_millis(50);
        let mut since = None;
        assert!(!hung(&mut since, false, false, after), "a candidate");
        assert_eq!(since, None);
        assert!(!hung(&mut since, false, true, after), "just went unready");
        std::thread::sleep(after);
        assert!(!hung(&mut since, true, true, after), "answered again");
        assert_eq!(since, None);
        assert!(!hung(&mut since, false, true, after));
        std::thread::sleep(after);
        assert!(hung(&mut since, false, true, after));
    }

    #[tokio::test]
    async fn migrations_wait_out_the_leases_a_dead_instance_held() {
        use std::os::unix::process::ExitStatusExt as _;
        let (exit, receiver) = watch::channel(None);
        let instance = instance(receiver);
        let clean = |raw| InstanceExit {
            status: Ok(ExitStatus::from_raw(raw)),
            ..gone()
        };

        exit.send_replace(Some(clean(0)));
        assert_eq!(instance.finish_handoff().await.unwrap(), None);
        // One that never handed off, replaced before its leases lapsed.
        let earlier = Instant::now() + Duration::from_secs(5);
        *instance.inherited_leases.lock().unwrap() = Some(earlier);
        assert_eq!(instance.finish_handoff().await.unwrap(), Some(earlier));

        exit.send_replace(Some(clean(libc::SIGKILL)));
        let lapse = instance.finish_handoff().await.unwrap().unwrap();
        assert!(lapse > earlier && lapse <= Instant::now() + OWNERSHIP_LEASE);

        exit.send_replace(Some(InstanceExit {
            reaped: false,
            ..gone()
        }));
        assert!(instance.finish_handoff().await.is_err());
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
