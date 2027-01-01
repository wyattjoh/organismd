//! Runs each App's Outbound filter (`crate::outbound`, ADR 0035) as a child
//! process of its own.
//!
//! An App's Instances share one [`Filter`], so a Roll keeps it. It ends with
//! the last Instance that holds it, or at once on a fence.

use std::collections::{BTreeMap, VecDeque};
use std::os::unix::fs::DirBuilderExt as _;
use std::path::{Path, PathBuf};
use std::process::{ExitStatus, Stdio};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use anyhow::{Context as _, anyhow, bail};
use serde::Serialize;
use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
use tokio::process::{Child, ChildStdin, Command};
use tokio::sync::{Notify, oneshot, watch};
use tokio_util::sync::CancellationToken;

use super::{Backoff, Entry, Error, Supervisor};
use crate::outbound::READY;
use crate::outbound::policy::{Destination, HostedMachine, Policy, Reason};
use crate::sandbox::{self, Sandbox};
use crate::{process, tailscale, token};

/// How long a filter has to listen once it starts, and to take up each later
/// policy.
const START_TIMEOUT: Duration = Duration::from_secs(10);
/// What each filter's own directory in the socket directory is named with. The
/// socket's path stays shorter than `tailscaled`'s, whose length is checked.
const DIR_PREFIX: &str = "out-";
const SOCKET: &str = "s";

/// What every App's filter has in common.
#[derive(Default)]
pub struct Filters {
    /// organismd's own program, which is the filter's too.
    program: PathBuf,
    /// The directory only organismd's user can enter.
    root: PathBuf,
    policy: Policy,
    api_apps: Vec<String>,
    /// Each filter holds a receiver until its process is gone.
    tasks: watch::Sender<()>,
    stop: CancellationToken,
}

impl Filters {
    /// Filters with their sockets under `root`, refusing what `settings` denies
    /// every Instance.
    pub fn new(root: PathBuf, settings: &sandbox::Settings) -> anyhow::Result<Self> {
        Ok(Self {
            program: std::env::current_exe()
                .and_then(|program| program.canonicalize())
                .context("find organismd's own program")?,
            root,
            policy: Policy {
                port_range: settings.port_range,
                api_port: settings.api_port,
                pingap_port: settings.pingap_port,
                store_port: settings.s3_port,
                ..Policy::default()
            },
            api_apps: settings.api_apps.clone(),
            tasks: watch::Sender::new(()),
            stop: CancellationToken::new(),
        })
    }

    /// Removes the directories of an organismd that didn't stop cleanly.
    pub(super) fn sweep(&self) {
        let Ok(entries) = std::fs::read_dir(&self.root) else {
            return;
        };
        for entry in entries.flatten() {
            if (entry.file_name().to_str()).is_some_and(|name| name.starts_with(DIR_PREFIX)) {
                remove(&entry.path());
            }
        }
    }

    /// Kills every filter and waits until all are gone.
    pub(super) async fn stop(&self) {
        self.stop.cancel();
        self.tasks.closed().await;
    }
}

fn remove(dir: &Path) {
    if let Err(error) = std::fs::remove_dir_all(dir)
        && error.kind() != std::io::ErrorKind::NotFound
    {
        eprintln!("organismd: remove {}: {error}", dir.display());
    }
}

/// An App's filter as its view reports it.
#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct OutboundView {
    pub running: bool,
    pub pid: Option<u32>,
    /// How often organismd restarted it after it exited on its own.
    pub restarts: u32,
    /// Why it isn't running, while a restart waits.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
    /// How many calls it refused since it first started, by reason.
    pub refused: BTreeMap<Reason, u64>,
}

/// The destinations an App declares, and the how manieth they are for its
/// filter.
#[derive(Clone, Default)]
struct Declared {
    revision: u64,
    destinations: Vec<Destination>,
}

/// One App's running filter. Dropping it kills the process.
pub(super) struct Filter {
    dir: PathBuf,
    declared: watch::Sender<Declared>,
    /// The revision the filter goes by.
    taken_up: watch::Receiver<u64>,
    view: Arc<Mutex<OutboundView>>,
    stop: CancellationToken,
    /// Cancelled once the process is gone.
    ended: CancellationToken,
}

impl Filter {
    /// The directory that holds its socket and nothing else.
    pub(super) fn dir(&self) -> &Path {
        &self.dir
    }

    pub(super) fn socket(&self) -> PathBuf {
        self.dir.join(SOCKET)
    }

    pub(super) fn view(&self) -> OutboundView {
        self.view.lock().unwrap().clone()
    }

    /// Has it permit `destinations` and no others, and waits until no call
    /// goes by the ones before: the process took them up, is gone, or was
    /// killed for not answering.
    async fn declare(&self, destinations: Vec<Destination>) {
        let changed = self.declared.send_if_modified(|declared| {
            let changed = declared.destinations != destinations;
            if changed {
                declared.revision += 1;
                declared.destinations = destinations;
            }
            changed
        });
        if !changed {
            return;
        }
        let revision = self.declared.borrow().revision;
        let mut taken_up = self.taken_up.clone();
        let taken_up = taken_up.wait_for(|taken_up| *taken_up >= revision);
        // Longer than the process has: one that is down goes by nothing.
        let _ = tokio::time::timeout(2 * START_TIMEOUT, taken_up).await;
    }

    /// Kills it, once its App's last Instance has drained.
    pub(super) async fn stop(&self) {
        self.stop.cancel();
        self.ended.cancelled().await;
    }
}

impl Drop for Filter {
    fn drop(&mut self) {
        self.stop.cancel();
    }
}

impl Supervisor {
    /// The destinations the App's filter permits: those of its last Commit,
    /// none without the Sandbox, which would let a Worker go round the
    /// filter, a machine to call them from, or App machines turned on.
    fn declared_by(&self, entry: &Entry) -> Vec<Destination> {
        if self.sandbox.is_none() || !self.app_machines || entry.machine.is_none() {
            return Vec::new();
        }
        (entry.deployed.as_ref()).map_or_else(Vec::new, |deployed| deployed.outbound.clone())
    }

    /// Has App `app`'s running filter go by its last Commit.
    pub(super) async fn declare_outbound(&self, app: &str) {
        let declared = self.live_entry(app, |entry| {
            Some((entry.filter.upgrade()?, self.declared_by(entry)))
        });
        // One being deleted stops its filter.
        if let Ok(Some((filter, destinations))) = declared {
            filter.declare(destinations).await;
        }
    }

    /// App `app`'s filter: the one its Instances use, or a new one that
    /// listens. The caller holds the App's Roll lock.
    pub(super) async fn outbound_filter(&self, app: &str) -> Result<Arc<Filter>, Error> {
        let (running, destinations) = self.live_entry(app, |entry| {
            (entry.filter.upgrade(), self.declared_by(entry))
        })?;
        if let Some(filter) = running.filter(|filter| !filter.stop.is_cancelled()) {
            return Ok(filter);
        }
        let filter = self
            .start_filter(app, destinations)
            .await
            .with_context(|| format!("start App {app}'s outbound filter"))
            .map_err(Error::Internal)?;
        self.live_entry(app, |entry| entry.filter = Arc::downgrade(&filter))?;
        Ok(filter)
    }

    async fn start_filter(
        &self,
        app: &str,
        destinations: Vec<Destination>,
    ) -> anyhow::Result<Arc<Filter>> {
        let filters = &self.filters;
        // Before anything starts, so `Filters::stop` waits for it.
        let running = filters.tasks.subscribe();
        tailscale::ensure_socket_dir(&filters.root)?;
        let name = format!("{DIR_PREFIX}{}", token::hex(&token::random::<4>()?));
        let dir = filters.root.canonicalize()?.join(name);
        (std::fs::DirBuilder::new().mode(0o700).create(&dir))
            .with_context(|| format!("create {}", dir.display()))?;
        // Made before the machine starts, so the filter can be granted it.
        let machine_socket = match &self.tailscale {
            Some(tailscale) => Some(tailscale.machine_socket(app)?),
            None => None,
        };
        let (taken_up, taken) = watch::channel(0);
        let filter = Arc::new(Filter {
            dir: dir.clone(),
            declared: watch::Sender::new(Declared {
                revision: 0,
                destinations,
            }),
            taken_up: taken,
            view: Arc::new(Mutex::new(OutboundView {
                running: false,
                pid: None,
                restarts: 0,
                error: None,
                refused: BTreeMap::new(),
            })),
            stop: filters.stop.child_token(),
            ended: CancellationToken::new(),
        });
        let granted = filters.api_apps.iter().any(|name| name == app);
        let task = Task {
            app: app.to_string(),
            program: filters.program.clone(),
            dir,
            policy: Policy {
                api_port: filters.policy.api_port.filter(|_| !granted),
                api_service: (self.tailscale.as_ref())
                    .and_then(|tailscale| tailscale.api_service())
                    .filter(|_| !granted)
                    .map(str::to_string),
                machine_socket,
                ..filters.policy.clone()
            },
            suffix: match &self.tailscale {
                Some(tailscale) => tailscale.suffix(),
                None => watch::channel(None).1,
            },
            hosted: match &self.tailscale {
                Some(tailscale) => tailscale.hosted(),
                None => watch::channel(BTreeMap::new()).1,
            },
            declared: filter.declared.subscribe(),
            taken_up,
            sent: VecDeque::new(),
            sandbox: self.sandbox.clone(),
            view: filter.view.clone(),
            stop: filter.stop.clone(),
            fence: self.bucket.fence().clone(),
            changed: self.changed.clone(),
        };
        let (ready, listens) = oneshot::channel();
        let ended = filter.ended.clone().drop_guard();
        tokio::spawn(async move {
            let dir = task.dir.clone();
            task.supervise(ready).await;
            remove(&dir);
            drop(ended);
            drop(running);
        });
        // Dropping `filter` on an error stops the task.
        match listens.await {
            Ok(started) => started.map_err(|error| anyhow!("{error}"))?,
            Err(_) => bail!("organismd is stopping"),
        }
        Ok(filter)
    }
}

/// What runs one App's filter.
struct Task {
    app: String,
    program: PathBuf,
    dir: PathBuf,
    policy: Policy,
    /// The MagicDNS suffix, as the Tailnet node learns it.
    suffix: watch::Receiver<Option<String>>,
    /// The machines organismd runs, by App.
    hosted: watch::Receiver<BTreeMap<Option<String>, HostedMachine>>,
    declared: watch::Receiver<Declared>,
    taken_up: watch::Sender<u64>,
    /// The revision of each policy the process hasn't taken up yet.
    sent: VecDeque<u64>,
    sandbox: Option<Sandbox>,
    view: Arc<Mutex<OutboundView>>,
    stop: CancellationToken,
    fence: CancellationToken,
    changed: Arc<Notify>,
}

/// Whom to tell that the first process listens, or why it doesn't.
type Ready = Option<oneshot::Sender<Result<(), String>>>;

impl Task {
    /// Keeps a process running until the filter is stopped or the lease lost,
    /// starting it again with backoff when it exits. Gives up only when the
    /// first never listened.
    async fn supervise(mut self, ready: oneshot::Sender<Result<(), String>>) {
        let mut ready = Some(ready);
        let mut backoff = Backoff::default();
        loop {
            let started = Instant::now();
            let exit = match self.run(&mut ready).await {
                Ok(Some(status)) => format!("the outbound filter exited ({status})"),
                Ok(None) => return,
                Err(error) => format!("{error:#}"),
            };
            if let Some(ready) = ready.take() {
                let _ = ready.send(Err(exit));
                return;
            }
            let delay = backoff.delay(started.elapsed());
            eprintln!(
                "organismd: App {}: {exit}; starting it again in {}s",
                self.app,
                delay.as_secs_f64()
            );
            {
                let mut view = self.view.lock().unwrap();
                view.running = false;
                view.pid = None;
                view.restarts += 1;
                view.error = Some(exit);
            }
            self.changed.notify_one();
            tokio::select! {
                () = tokio::time::sleep(delay) => {}
                () = self.stopped() => return,
            }
        }
    }

    async fn stopped(&self) {
        tokio::select! {
            () = self.stop.cancelled() => {}
            () = self.fence.cancelled() => {}
        }
    }

    /// Runs one process until it exits by itself, returning its status, or
    /// until it is stopped, returning `None`.
    async fn run(&mut self, ready: &mut Ready) -> anyhow::Result<Option<ExitStatus>> {
        let mut child = self.spawn().await?;
        let mut stdin = child.stdin.take().expect("piped");
        let mut stdout = child.stdout.take().expect("piped");
        self.sent.clear();
        self.send_policy(&mut stdin).await?;
        let mut reports = [0; 1024];
        let mut reporting = true;
        let late = tokio::time::sleep(START_TIMEOUT);
        tokio::pin!(late);
        loop {
            tokio::select! {
                biased;
                () = self.stop.cancelled() => return kill(child).await,
                () = self.fence.cancelled() => return kill(child).await,
                status = child.wait() => return Ok(Some(status?)),
                read = stdout.read(&mut reports), if reporting => {
                    let read = read.unwrap_or(0);
                    reporting = read != 0;
                    self.take_reports(&reports[..read], child.id(), ready);
                }
                // Left running, it would go by the policy before.
                () = &mut late, if !self.sent.is_empty() => {
                    bail!("the outbound filter didn't take up its policy within {}s", START_TIMEOUT.as_secs())
                }
                () = changed(&mut self.suffix) => self.update(&mut stdin, late.as_mut()).await?,
                () = changed(&mut self.hosted) => self.update(&mut stdin, late.as_mut()).await?,
                () = changed(&mut self.declared) => self.update(&mut stdin, late.as_mut()).await?,
            }
        }
    }

    async fn spawn(&self) -> anyhow::Result<Child> {
        let socket = self.dir.join(SOCKET);
        if let Err(error) = std::fs::remove_file(&socket)
            && error.kind() != std::io::ErrorKind::NotFound
        {
            return Err(error).with_context(|| format!("remove {}", socket.display()));
        }
        let ruleset = match &self.sandbox {
            Some(sandbox) => Some(
                (sandbox.prepare_filter(
                    &self.program,
                    &self.dir,
                    (self.policy.machine_socket.as_deref()).and_then(Path::parent),
                    &self.app,
                ))
                .await
                .context("confine the outbound filter")?,
            ),
            None => None,
        };
        let mut command = Command::new(&self.program);
        command
            .arg("outbound-filter")
            .arg("--socket")
            .arg(&socket)
            .env_clear()
            // Where to find CA certificates, and nothing else.
            .envs(process::inherited_env().filter(|(key, _)| key.starts_with("SSL_CERT_")))
            .current_dir("/")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::inherit())
            .kill_on_drop(true);
        process::close_inherited(&mut command);
        process::supervise(&mut command, ruleset);
        command.spawn().context("start the outbound filter")
    }

    /// Sends a changed policy, which the process must take up in time unless
    /// it is late with another.
    async fn update(
        &mut self,
        stdin: &mut ChildStdin,
        late: std::pin::Pin<&mut tokio::time::Sleep>,
    ) -> anyhow::Result<()> {
        if self.sent.is_empty() {
            late.reset(tokio::time::Instant::now() + START_TIMEOUT);
        }
        self.send_policy(stdin).await
    }

    async fn send_policy(&mut self, stdin: &mut ChildStdin) -> anyhow::Result<()> {
        self.policy
            .magic_dns_suffix
            .clone_from(&self.suffix.borrow_and_update());
        self.policy.hosted = self.hosted.borrow_and_update().values().cloned().collect();
        let declared = self.declared.borrow_and_update().clone();
        self.policy.destinations = declared.destinations;
        self.sent.push_back(declared.revision);
        let mut line = serde_json::to_vec(&self.policy)?;
        line.push(b'\n');
        // A process that is gone is seen by its exit, and one that reads
        // nothing must not hold up a stop.
        let sent = tokio::select! {
            sent = tokio::time::timeout(START_TIMEOUT, stdin.write_all(&line)) => sent,
            () = self.stopped() => return Ok(()),
        };
        if sent.is_err() {
            bail!("the outbound filter doesn't read its policy");
        }
        Ok(())
    }

    /// Takes up what the filter reported. It reads what the internet sends,
    /// so nothing it says is trusted beyond a known byte.
    fn take_reports(&mut self, reports: &[u8], pid: Option<u32>, ready: &mut Ready) {
        let mut view = self.view.lock().unwrap();
        let mut notable = false;
        for &report in reports {
            if report == READY {
                if let Some(revision) = self.sent.pop_front() {
                    self.taken_up.send_replace(revision);
                }
                view.running = true;
                view.pid = pid;
                view.error = None;
                notable = true;
                if let Some(ready) = ready.take() {
                    let _ = ready.send(Ok(()));
                }
            } else if let Some(reason) = Reason::from_byte(report) {
                let count = view.refused.entry(reason).or_default();
                *count += 1;
                // A Worker decides how often this happens, so log ever fewer.
                if count.is_power_of_two() {
                    notable = true;
                    eprintln!(
                        "organismd: App {}: refused an outbound call: {} ({} so far)",
                        self.app,
                        reason.message(),
                        count
                    );
                }
            }
        }
        if notable {
            self.changed.notify_one();
        }
    }
}

/// Waits for a change, for good once nobody is left to make one.
async fn changed<T>(receiver: &mut watch::Receiver<T>) {
    if receiver.changed().await.is_err() {
        std::future::pending().await
    }
}

async fn kill(mut child: Child) -> anyhow::Result<Option<ExitStatus>> {
    let _ = child.kill().await;
    Ok(None)
}
