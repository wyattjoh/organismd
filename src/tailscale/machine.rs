//! App machines (ADR 0035): one `tailscaled` for each App whose Registry
//! record gives it a machine, joined under the name recorded there with an
//! ephemeral key and the App's tags, else `tailscale.appTags`. It serves the
//! App's Primary Worker over HTTPS 443 from that Worker's own listener, and
//! never advertises or serves a Tailscale Service. A machine the tailnet gave
//! any other name serves nothing, and one with other tags logs out and joins
//! again.
//!
//! Every serve config a machine gets closes its other ports, as the shared
//! node's does (`closed_ports`). While it serves nothing its shields are up
//! too, which let no connection in.

use std::collections::{BTreeMap, BTreeSet};
use std::net::{Ipv4Addr, SocketAddr};
use std::path::{Path, PathBuf};
use std::sync::atomic::Ordering;
use std::sync::{Arc, Mutex};

use anyhow::{Context, bail};
use serde::Serialize;
use serde_json::{Value, json};
use tokio::sync::watch;

use super::{
    DRAIN_TIMEOUT, Join, Keeper, Node, ProxyTarget, RECHECK_INTERVAL, Repeats, Served,
    ServiceState, ServiceView, Tailscaled, machine_config, machine_socket_path, same_tags,
    serve_config,
};
use crate::public::write_atomic;
use crate::supervisor::backoff::Backoff;

/// The file in a machine's state directory that lists the ports its serve
/// config may lead to, which `tailscaled` tells only once it has joined.
const PORTS_FILE: &str = "organismd-ports.json";

/// The file in a machine's state directory that says which App of its name it
/// belongs to, as the Registry record's `created`.
const APP_FILE: &str = "organismd-app.json";

/// Every App that has a machine, by name.
pub type AppMachines = BTreeMap<String, AppMachine>;

/// An App's machine as the supervisor hands it over.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AppMachine {
    /// Its name on the tailnet, as the Registry record holds it.
    pub name: String,
    /// The tags it should have; `None` for `tailscale.appTags`.
    pub tags: Option<Vec<String>>,
    /// Which App of its name this is, as the Registry record numbers it.
    pub created: u64,
    pub target: MachineTarget,
    /// The App is being deleted: a machine that runs goes on, so the Instance
    /// finishes the requests it accepted, but none is started, and one that
    /// doesn't run only holds its ports until [`Tailscaled::remove_machine`].
    pub draining: bool,
}

/// What an App's machine serves.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MachineTarget {
    /// Whatever it serves now: the App has no Instance yet that says where
    /// its Primary Worker listens.
    Unchanged,
    /// Nothing: the Primary Worker has no address.
    Nothing,
    /// The Primary Worker's listener on this loopback port.
    Listener { port: u16, accept_access_cap: bool },
}

/// Where an App's machine stands.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub enum MachineState {
    /// Not on the tailnet yet, or not yet told what to serve.
    Joining,
    /// On the tailnet under its name, with nothing to serve.
    Joined,
    /// On the tailnet under its name, serving the Primary Worker.
    Serving,
    /// Its latest step failed, and is retried.
    Error,
}

/// An App's machine as its view reports it.
#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct MachineView {
    pub name: String,
    pub state: MachineState,
    /// `https://<name>.<MagicDNS suffix>` once a node knows the suffix;
    /// `null` while the Primary Worker has no address.
    pub url: Option<String>,
    /// The tags the tailnet gave it.
    pub tags: Vec<String>,
    /// Its running `tailscaled`'s process id.
    pub pid: Option<u32>,
    /// How often its `tailscaled` exited on its own and was started again.
    pub restarts: u32,
    pub error: Option<String>,
}

impl MachineView {
    /// The machine `name` before anything is known of it.
    pub fn unknown(name: String) -> Self {
        Self {
            name,
            state: MachineState::Joining,
            url: None,
            tags: Vec::new(),
            pid: None,
            restarts: 0,
            error: None,
        }
    }

    /// The machine as the address of its App's Primary Worker, in the form
    /// a Worker's Tailscale Service takes there.
    pub fn as_service(&self) -> ServiceView {
        ServiceView {
            service: self.name.clone(),
            url: self.url.clone(),
            state: match self.state {
                MachineState::Joining | MachineState::Joined => ServiceState::Defining,
                MachineState::Serving => ServiceState::Serving,
                MachineState::Error => ServiceState::Error,
            },
            error: self.error.clone(),
        }
    }
}

/// What a pass found the machine to need next.
enum Next {
    /// Nothing: it serves what it should.
    Keep,
    /// To join the tailnet again.
    Join,
    /// To log out and join again, since it has other tags than it should. It
    /// serves nothing meanwhile.
    Retag,
}

/// The machines that run, by App.
#[derive(Default)]
pub(super) struct Machines {
    /// Set once organismd stops or loses the bucket: none starts after it.
    closed: bool,
    pub(super) running: BTreeMap<String, Arc<Machine>>,
}

/// One App's machine.
pub(super) struct Machine {
    pub(super) node: Node,
    created: u64,
    /// What to serve; `None` leaves what it serves as it is.
    target: watch::Sender<Option<Option<ProxyTarget>>>,
    /// How its last good pass left it, and the tags it had.
    settled: Mutex<(MachineState, Vec<String>)>,
}

impl Machine {
    fn name(&self) -> &str {
        &self.node.join.hostname
    }

    /// Starts its `tailscaled`.
    fn start(self: &Arc<Self>) {
        let keeper = self.clone();
        let task = tokio::spawn(async move { keeper.node.supervise(&*keeper).await });
        *self.node.task.lock().unwrap() = Some(task);
    }

    /// Whether its `tailscaled` was started and not stopped since.
    fn started(&self) -> bool {
        self.node.task.lock().unwrap().is_some()
    }

    /// Records whose state its directory holds.
    fn claim_state(&self) -> anyhow::Result<()> {
        if state_owner(&self.node.state_dir) == Some(self.created) {
            return Ok(());
        }
        let owner = json!(self.created).to_string();
        write_atomic(&self.node.state_dir.join(APP_FILE), owner.as_bytes())
    }

    fn set_target(&self, target: MachineTarget) {
        let target = match target {
            MachineTarget::Unchanged => return,
            MachineTarget::Nothing => None,
            MachineTarget::Listener {
                port,
                accept_access_cap,
            } => Some(ProxyTarget {
                address: SocketAddr::from((Ipv4Addr::LOCALHOST, port)),
                accept_access_cap,
            }),
        };
        self.target.send_if_modified(|current| {
            let changed = *current != Some(target);
            *current = Some(target);
            changed
        });
    }

    /// Sets the tags it should have, which its next pass compares with those
    /// the tailnet gives it.
    fn set_tags(&self, tags: Vec<String>) {
        let previous = std::mem::replace(&mut *self.node.join.tags.lock().unwrap(), tags.clone());
        if previous != tags {
            self.target.send_modify(|_| {});
        }
    }

    /// The port it was last told to serve, whether or not it does yet.
    pub(super) fn target_port(&self) -> Option<u16> {
        let target = (*self.target.borrow()).flatten()?;
        Some(target.address.port())
    }

    /// Records how a pass left the machine, waking status's subscribers.
    fn settle(&self, state: MachineState, tags: Vec<String>) {
        let settled = (state, tags);
        let previous = std::mem::replace(&mut *self.settled.lock().unwrap(), settled.clone());
        if previous != settled {
            self.node.notify();
        }
        if previous.0 != state && state == MachineState::Serving {
            println!(
                "organismd: {}its machine {} is serving",
                self.node.who,
                self.name()
            );
        }
    }

    /// Empties the serve config an organismd that didn't stop cleanly left:
    /// its port may be another Worker's by now. Nothing once this process
    /// knows what the machine serves. Hold `writes`.
    async fn clear_leftover(&self) -> anyhow::Result<()> {
        if self.node.served.borrow().known {
            return Ok(());
        }
        self.node.serve_nothing().await?;
        self.node.served.send_replace(Served {
            known: true,
            ..Served::default()
        });
        self.remember_ports(&BTreeSet::new())
    }

    /// Records the ports Serve may lead to for the next organismd.
    fn remember_ports(&self, ports: &BTreeSet<u16>) -> anyhow::Result<()> {
        let path = self.node.state_dir.join(PORTS_FILE);
        let ports = json!(ports).to_string();
        if std::fs::read_to_string(&path).is_ok_and(|recorded| recorded == ports) {
            return Ok(());
        }
        write_atomic(&path, ports.as_bytes())
    }

    /// The ports an earlier organismd recorded.
    fn recorded_ports(state_dir: &Path) -> anyhow::Result<Vec<u16>> {
        let path = state_dir.join(PORTS_FILE);
        let ports = std::fs::read(&path).with_context(|| format!("read {}", path.display()))?;
        serde_json::from_slice(&ports).with_context(|| format!("parse {}", path.display()))
    }

    /// Serves `config`, which leads to `port`, or nothing without one. The
    /// shields are down only while it serves. Only starting or stopping to
    /// serve changes what port 443 does, which raises them meanwhile: another
    /// `port` is one write. Hold `writes`.
    async fn serve(&self, config: Value, port: Option<u16>) -> anyhow::Result<()> {
        if port.is_none() {
            self.node.local.set_shields(true).await?;
        }
        let current = self.node.close_ports(port.is_some()).await?;
        let mut possible = self.node.proxied();
        possible.extend(port);
        self.remember_ports(&possible)?;
        let ports = port.map(|port| (self.name().to_string(), port));
        (self.node)
            .serve(current, config, ports.into_iter().collect())
            .await?;
        self.remember_ports(&self.node.proxied())?;
        if port.is_some() {
            self.node.local.set_shields(false).await?;
        }
        Ok(())
    }

    /// One pass: checks that the tailnet gave the machine its own name and
    /// tags, then serves `target` and nothing else. Under any other name or
    /// tags it serves nothing. Hold `writes`.
    async fn pass(&self, target: Option<Option<ProxyTarget>>) -> anyhow::Result<Next> {
        let node = &self.node;
        let status = node.status().await?;
        match status.backend_state.as_str() {
            "Running" => {}
            "NeedsLogin" | "Stopped" => {
                self.settle(MachineState::Joining, Vec::new());
                return Ok(Next::Join);
            }
            other => bail!("tailscaled is {other}"),
        }
        // First, whatever the target. Only now does tailscaled show and change
        // the config its state holds; until now the shields kept it unused.
        self.clear_leftover().await?;
        // One that holds a tag of organismd's own can't log in with it again,
        // so it serves nothing until its App has others.
        let wanted = node.join.tags();
        let tagged = status.has_tags(&wanted) && node.join.refused(&wanted).is_none();
        let suffix = status.magic_dns_suffix;
        if suffix.is_empty() {
            bail!("the machine has no MagicDNS suffix yet");
        }
        node.diagnostics.lock().unwrap().magic_dns_suffix = Some(suffix.clone());
        let (dns_name, tags) = (status.self_node)
            .map(|node| (node.dns_name, node.tags.unwrap_or_default()))
            .unwrap_or_default();
        let nothing = || serve_config(&BTreeMap::new(), "");
        let given = dns_name.trim_end_matches('.');
        if given != format!("{}.{suffix}", self.name()) {
            self.serve(nothing(), None).await?;
            bail!(
                "the tailnet named the machine {given:?}, not {name}, so it serves nothing; another device or Tailscale Service has the name {name}: free the name, then remove this machine from the tailnet, and organismd joins it again",
                name = self.name()
            );
        }
        if !tagged {
            self.serve(nothing(), None).await?;
            self.settle(MachineState::Joining, tags);
            return Ok(Next::Retag);
        }
        let Some(target) = target else {
            self.settle(MachineState::Joining, tags);
            return Ok(Next::Keep);
        };
        let config = target.map_or_else(nothing, |proxy| {
            machine_config(self.name(), &suffix, &proxy)
        });
        let port = target.map(|proxy| proxy.address.port());
        self.serve(config, port).await?;
        let state = match target {
            Some(_) => MachineState::Serving,
            None => MachineState::Joined,
        };
        self.settle(state, tags);
        Ok(Next::Keep)
    }

    /// Stops serving, then stops `tailscaled`, keeping the machine's state. A
    /// login under way may end first: killed in the middle, `tailscaled` could
    /// leave a device that holds the name and that it has no key for.
    pub(super) async fn stop(&self) {
        if !self.started() {
            return;
        }
        let drain = async {
            let joined = tokio::time::timeout(DRAIN_TIMEOUT, async {
                let _joining = self.node.joining.lock().await;
                self.node.leaving.cancel();
            });
            let (drained, _) = tokio::join!(self.drain(), joined);
            if let Err(error) = drained {
                eprintln!("organismd: {}{error:#}", self.node.who);
            }
        };
        self.node.stop(drain).await;
    }

    /// Lets no connection in any more and serves nothing.
    async fn drain(&self) -> anyhow::Result<()> {
        // First, so no pass that starts after a running one serves again.
        self.node.draining.store(true, Ordering::SeqCst);
        tokio::time::timeout(DRAIN_TIMEOUT, async {
            let _writing = self.node.writes.lock().await;
            self.node.local.set_shields(true).await?;
            // Empty, it serves nothing. Without a login it always reads so,
            // and can't be written.
            if self.node.local.serve_config().await?.1 != json!({}) {
                self.node.serve_nothing().await?;
            }
            // Unknown, the config may only be hidden until the next login.
            if self.node.served.borrow().known {
                self.remember_ports(&BTreeSet::new())?;
            }
            Ok(())
        })
        .await
        .unwrap_or_else(|_| Err(anyhow::anyhow!("timed out after {DRAIN_TIMEOUT:?}")))
        .context("empty its machine's serve config")
    }

    /// Lets no connection in any more, serves nothing and logs out, which
    /// removes an ephemeral machine from the tailnet at once. It may have been
    /// started just for this. Stop `tailscaled` afterwards, whatever the
    /// outcome: one whose logout failed has dropped its key from memory and
    /// can log out only once it starts again.
    async fn leave(&self) -> anyhow::Result<()> {
        // First, so no pass that starts after a running one serves again.
        self.node.draining.store(true, Ordering::SeqCst);
        {
            // A login under way ends first, or its device would stay.
            let _joining = self.node.joining.lock().await;
            self.node.leaving.cancel();
        }
        let _writing = self.node.writes.lock().await;
        self.node.status_once(|_| true).await?;
        (self.node.local.set_shields(true).await).context("raise its shields")?;
        // Without a login it serves nothing and its config can't be read. So
        // it is after a logout that failed, or whose answer got lost.
        if self.node.settled_status().await?.backend_state != "NeedsLogin" {
            self.node.bring_up(&self.node.join.tags(), None).await?;
            (self.node.serve_nothing().await).context("empty its serve config")?;
        }
        // Once logged out, this does nothing.
        self.node
            .local
            .post("/localapi/v0/logout", json!({}))
            .await?;
        Ok(())
    }
}

impl Keeper for Machine {
    /// Raises the shields until the first pass has cleared what an earlier
    /// organismd left. A config this one wrote may go on, unless the App's
    /// tags changed while `tailscaled` was down.
    async fn prepare(&self) -> anyhow::Result<()> {
        let _writing = self.node.writes.lock().await;
        let tagged = same_tags(&self.settled.lock().unwrap().1, &self.node.join.tags());
        let may_go_on = tagged || self.node.proxied().is_empty();
        if may_go_on && self.node.served.borrow().known {
            return Ok(());
        }
        self.node.local.set_shields(true).await
    }

    /// The first pass closes the ports; until then the shields stay up.
    async fn joined(&self) -> anyhow::Result<()> {
        self.claim_state()
    }

    /// Runs a pass whenever the target changes, retrying a failed one with
    /// backoff and checking a good one again now and then. Logs out and joins
    /// again without `writes`, which a drain needs in time.
    async fn keep(&self) -> anyhow::Result<()> {
        let mut targets = self.target.subscribe();
        let mut backoff = Backoff::default();
        let mut repeats = Repeats::default();
        loop {
            let passed = {
                let _writing = self.node.writes.lock().await;
                if self.node.draining.load(Ordering::SeqCst) {
                    None
                } else {
                    let target = *targets.borrow_and_update();
                    Some(self.pass(target).await)
                }
            };
            let kept = match passed {
                // The stop that drained it ends tailscaled.
                None => return std::future::pending().await,
                Some(Ok(Next::Join)) => return Ok(()),
                Some(Ok(Next::Keep)) => Ok(()),
                Some(Ok(Next::Retag)) => match self.node.retag().await {
                    Ok(()) => continue,
                    Err(error) if error.is::<super::Restart>() => return Err(error),
                    Err(error) => Err(error),
                },
                Some(Err(error)) => Err(error),
            };
            let delay = match kept {
                Ok(()) => {
                    backoff = Backoff::default();
                    repeats = Repeats::default();
                    self.node.record_error(None);
                    RECHECK_INTERVAL
                }
                Err(error) => self.node.retry(
                    &mut backoff,
                    &mut repeats,
                    "serve the App on its machine",
                    &format!("{error:#}"),
                ),
            };
            tokio::select! {
                () = tokio::time::sleep(delay) => {}
                changed = targets.changed() => {
                    if changed.is_err() {
                        return Ok(());
                    }
                }
            }
        }
    }

    /// The node's own error already says so.
    fn off_tailnet(&self, _error: &str) {}
}

impl Tailscaled {
    /// Sets the Apps with a machine: starts each that doesn't run yet, and
    /// has each serve its App's Primary Worker under its App's tags. A deleted
    /// App's that doesn't run is only listed, which keeps the ports it may
    /// lead to from others, until [`Self::remove_machine`].
    pub fn set_machines(&self, apps: AppMachines) {
        let mut machines = self.machines.lock().unwrap();
        if machines.closed {
            return;
        }
        for (app, wanted) in apps {
            let tags = wanted.tags.unwrap_or_else(|| self.config.app_tags.clone());
            if let Some(machine) = machines.running.get(&app) {
                machine.set_tags(tags);
                machine.set_target(wanted.target);
                continue;
            }
            let state_dir = self.state_dir_of(&app);
            if wanted.draining {
                if matches!(state_dir.try_exists(), Ok(false)) {
                    continue;
                }
            } else if let Err(error) = remove_foreign_state(&state_dir, wanted.created) {
                eprintln!("organismd: App {app}: its machine doesn't start: {error:#}");
                continue;
            }
            let machine = self.new_machine(&app, wanted.name, tags, wanted.created);
            machine.set_target(wanted.target);
            if !wanted.draining {
                machine.start();
            }
            machines.running.insert(app, machine);
        }
    }

    fn state_dir_of(&self, app: &str) -> PathBuf {
        machine_state_dir(&self.data_dir.join("apps").join(app))
    }

    fn new_machine(
        &self,
        app: &str,
        name: String,
        tags: Vec<String>,
        created: u64,
    ) -> Arc<Machine> {
        let state_dir = self.state_dir_of(app);
        // A machine without state never served anything.
        let known = matches!(state_dir.try_exists(), Ok(false));
        let left = match known {
            true => Ok(Vec::new()),
            false => Machine::recorded_ports(&state_dir),
        };
        let unlisted = left.is_err();
        if let Err(error) = &left {
            eprintln!(
                "organismd: App {app}: no App gets a new port until its machine's serve config is emptied, since the ports it may lead to are unknown: {error:#}"
            );
        }
        let doubtful = (left.unwrap_or_default().into_iter())
            .map(|port| (port, Some(name.clone())))
            .collect();
        let node = Node::new(
            Some(app),
            Join {
                hostname: name,
                tags: Mutex::new(tags),
                refused: (self.config.tags.iter())
                    .chain(self.config.api_service_tags.iter().flatten())
                    .cloned()
                    .collect(),
                ephemeral: true,
                port: 0,
            },
            state_dir,
            machine_socket_path(&self.data_dir, app),
            self.node.api.clone(),
            self.hosted.clone(),
        );
        node.served.send_replace(Served {
            known,
            doubtful,
            unlisted,
            ..Served::default()
        });
        if let Some(changed) = self.node.changed.get() {
            let _ = node.changed.set(changed.clone());
        }
        let machine = Machine {
            node,
            created,
            target: watch::channel(None).0,
            settled: Mutex::new((MachineState::Joining, Vec::new())),
        };
        if known {
            // So an organismd that finds the state can tell it served nothing.
            let recorded = (machine.node.create_state_dir())
                .and_then(|()| machine.remember_ports(&BTreeSet::new()))
                .and_then(|()| machine.claim_state());
            if let Err(error) = recorded {
                eprintln!("organismd: {}{error:#}", machine.node.who);
            }
        }
        Arc::new(machine)
    }

    pub(super) fn machine(&self, app: &str) -> Option<Arc<Machine>> {
        self.machines.lock().unwrap().running.get(app).cloned()
    }

    /// Logs the machine `name` of `app`, whose Instance has stopped, out of
    /// the tailnet, which frees its name, then stops it and removes its state.
    /// One that doesn't run but has state, as after a restart during the
    /// delete, is started for it. After a failure it is stopped too, and holds
    /// the ports it may lead to until a later call succeeds.
    pub async fn remove_machine(&self, app: &str, name: &str, created: u64) -> anyhow::Result<()> {
        let Some(machine) = self.leaving_machine(app, name, created)? else {
            return Ok(());
        };
        let left = machine.leave().await;
        // Listed until it has stopped, so a fence meanwhile kills it.
        machine.node.stop(async {}).await;
        left.with_context(|| format!("log App {app}'s machine {name} out of the tailnet"))?;
        remove_state(&machine.node.state_dir)?;
        self.forget(&mut self.machines.lock().unwrap(), app);
        println!("organismd: App {app}: its machine {name} left the tailnet");
        Ok(())
    }

    /// The machine of `app` with a `tailscaled` to log out: the one that runs,
    /// or else one started on its state only to leave; `None` without state.
    fn leaving_machine(
        &self,
        app: &str,
        name: &str,
        created: u64,
    ) -> anyhow::Result<Option<Arc<Machine>>> {
        let mut machines = self.machines.lock().unwrap();
        if let Some(machine) = machines.running.get(app)
            && machine.started()
        {
            return Ok(Some(machine.clone()));
        }
        if machines.closed {
            bail!("organismd is stopping");
        }
        let state_dir = self.state_dir_of(app);
        let exists =
            (state_dir.try_exists()).with_context(|| format!("inspect {}", state_dir.display()))?;
        if !exists {
            self.forget(&mut machines, app);
            return Ok(None);
        }
        // It never logs in again, so its tags don't matter.
        let machine = self.new_machine(app, name.to_string(), Vec::new(), created);
        machine.node.leaving.cancel();
        machine.start();
        machines.running.insert(app.to_string(), machine.clone());
        Ok(Some(machine))
    }

    /// Forgets the machine of `app`, which the Outbound filters no longer have
    /// to know either.
    fn forget(&self, machines: &mut super::Machines, app: &str) {
        machines.running.remove(app);
        self.hosted.send_modify(|hosted| {
            hosted.remove(&Some(app.to_string()));
        });
    }

    /// Lets no machine start any more and returns those that run.
    pub(super) fn close_machines(&self) -> Vec<Arc<Machine>> {
        let mut machines = self.machines.lock().unwrap();
        machines.closed = true;
        machines.running.values().cloned().collect()
    }

    /// The machine `name` of `app` as the App's view reports it.
    pub fn machine_view(&self, app: &str, name: &str) -> MachineView {
        let url = |suffix: Option<String>| {
            let suffix = suffix
                .or_else(|| (self.node.diagnostics.lock().unwrap().magic_dns_suffix).clone())?;
            Some(format!("https://{name}.{suffix}"))
        };
        let unknown = MachineView::unknown(name.to_string());
        let Some(machine) = self.machine(app) else {
            return MachineView {
                url: url(None),
                error: Some("waiting for organismd to restore the App".to_string()),
                ..unknown
            };
        };
        let (state, tags) = machine.settled.lock().unwrap().clone();
        let (pid, restarts, error, suffix) = {
            let node = machine.node.diagnostics.lock().unwrap();
            let suffix = node.magic_dns_suffix.clone();
            (node.pid, node.restarts, node.error.clone(), suffix)
        };
        MachineView {
            state: match error {
                Some(_) => MachineState::Error,
                None => state,
            },
            url: url(suffix),
            tags,
            pid,
            restarts,
            error,
            ..unknown
        }
    }
}

/// The directory in `app_dir`, an App's data directory, that holds its
/// machine's state. No Instance is granted it, and removing an Instance's
/// directories leaves it.
pub fn machine_state_dir(app_dir: &Path) -> PathBuf {
    app_dir.join("tailscale")
}

/// Which App of its name the state in `state_dir` belongs to, when it says so.
fn state_owner(state_dir: &Path) -> Option<u64> {
    let owner = std::fs::read(state_dir.join(APP_FILE)).ok()?;
    serde_json::from_slice(&owner).ok()
}

/// Removes the state in `state_dir` unless it is that of the App numbered
/// `created`. An earlier App of the name can leave its state here when another
/// host finished its delete; the tailnet drops that device by itself.
fn remove_foreign_state(state_dir: &Path, created: u64) -> anyhow::Result<()> {
    if state_owner(state_dir) == Some(created) {
        return Ok(());
    }
    remove_state(state_dir)
}

fn remove_state(state_dir: &Path) -> anyhow::Result<()> {
    match std::fs::remove_dir_all(state_dir) {
        Err(error) if error.kind() != std::io::ErrorKind::NotFound => {
            Err(error).with_context(|| format!("remove {}", state_dir.display()))
        }
        _ => Ok(()),
    }
}
