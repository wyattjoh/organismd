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
use std::os::unix::fs::DirBuilderExt as _;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, Weak};
use std::time::Duration;

use anyhow::{Context, bail};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use tokio::sync::{Notify, watch};
use tokio_util::sync::CancellationToken;

use super::copies::{Found, Identity, Local, STATE_FILE};
use super::{
    Copies, DRAIN_TIMEOUT, Join, Keeper, LOGOUT_DUE, LOGOUT_FILE, Node, ProxyTarget,
    RECHECK_INTERVAL, Repeats, Served, ServiceState, ServiceView, Tailscaled, machine_config,
    machine_socket_path, same_tags, serve_config,
};
use crate::public::write_atomic;
use crate::supervisor::backoff::Backoff;

/// The file in a machine's state directory that lists the ports its serve
/// config may lead to, which `tailscaled` tells only once it has joined.
const PORTS_FILE: &str = "organismd-ports.json";

/// The file in a machine's state directory that says whose state it holds
/// ([`StateOwner`]).
const APP_FILE: &str = "organismd-app.json";

/// The file in a machine's state directory that lists the digests of the
/// sealed copies this host made of it, the last one and one whose write may
/// not have landed. Any other copy is a later one, from another host.
const COPY_FILE: &str = "organismd-copy.json";

/// Whose state a machine's state directory holds.
#[derive(Deserialize, Serialize)]
struct StateOwner {
    /// Which App of its name it belongs to, as the Registry record numbers it.
    created: u64,
    /// The name the machine joins the tailnet under. Another than the
    /// record's is one a Commit changed, which is logged out first.
    name: String,
}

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

/// Where the sealed copy of a machine's identity stands.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub enum MachineCopy {
    /// The bucket has one of its present identity.
    Stored,
    /// It is yet to be made, such as before the machine has joined.
    #[default]
    Pending,
    /// None is made, since organismd has no secrets identity.
    Unavailable,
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
    /// The sealed copy of its identity, which another host would need.
    pub copy: MachineCopy,
    /// Why the copy couldn't be made, which is retried.
    pub copy_error: Option<String>,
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
            copy: MachineCopy::default(),
            copy_error: None,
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
    /// What the supervisor last handed over.
    wanted: AppMachines,
    /// The Apps whose machine has a step to finish before it may run.
    readying: BTreeMap<String, Readying>,
    /// Held for each App whose machine is being logged out, so a rename and
    /// a delete never both do it.
    leaving: BTreeMap<String, Arc<tokio::sync::Mutex<()>>>,
}

/// A machine being logged out of a name a Commit changed
/// ([`Tailscaled::rename_machine`]), or looked for among the sealed copies
/// ([`Tailscaled::restore_machine`]).
#[derive(Default)]
struct Readying {
    /// Why its last step failed.
    error: Option<String>,
    /// Ends it: the App's delete has logged the machine out.
    ended: CancellationToken,
}

/// What a look for a machine's sealed copy came to.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Looked {
    NotYet,
    /// The state directory is the one to go by, if it holds any.
    AsItWas,
    /// The state directory now holds the identity it had.
    Restored,
}

/// What becomes of a machine that is logged out.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Leaving {
    /// It joins again as another device.
    ToJoinAgain,
    /// Its App is deleted. Its copy goes after the logout, since a delete
    /// retried on another host needs it to log the machine out.
    ForGood,
}

/// One App's machine.
pub(super) struct Machine {
    pub(super) node: Node,
    app: String,
    /// What runs the shared node, whose Service of the machine's name goes
    /// first.
    shared: Weak<Tailscaled>,
    created: u64,
    /// What to serve; `None` leaves what it serves as it is.
    target: watch::Sender<Option<Option<ProxyTarget>>>,
    /// How its last good pass left it, and the tags it had.
    settled: Mutex<(MachineState, Vec<String>)>,
    /// Where its sealed copy stands, and why that couldn't be made.
    copy: Mutex<(MachineCopy, Option<String>)>,
    /// The identity last copied. Held while the copy is written, and by
    /// whatever logs the machine out.
    copying: tokio::sync::Mutex<Option<Identity>>,
    /// Woken when the machine may have got another identity.
    relogged: Notify,
    /// Whether its identity came from its copy and it has yet to come up on it.
    restored: AtomicBool,
}

impl Machine {
    pub(super) fn name(&self) -> &str {
        &self.node.join.hostname
    }

    /// Whether it can go on as the App's machine `name`: it has that name and
    /// hasn't begun to leave the tailnet.
    fn fits(&self, name: &str) -> bool {
        self.name() == name && !self.node.leaving.is_cancelled()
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
        let recorded = state_owner(&self.node.state_dir);
        if recorded.is_some_and(|it| it.created == self.created && it.name == self.name()) {
            return Ok(());
        }
        let owner = json!(StateOwner {
            created: self.created,
            name: self.name().to_string(),
        })
        .to_string();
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
        // A device it was giving up goes, whatever its name and tags.
        if node.logout_due() {
            self.serve(nothing(), None).await?;
            self.settle(MachineState::Joining, tags);
            return Ok(Next::Retag);
        }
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
            self.node
                .bring_up(self, &self.node.join.tags(), None)
                .await?;
            (self.node.serve_nothing().await).context("empty its serve config")?;
            self.node.served.send_replace(Served {
                known: true,
                ..Served::default()
            });
            self.remember_ports(&BTreeSet::new())?;
        }
        // Once logged out, this does nothing.
        self.node.log_out(self).await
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
        if !self.node.logout_due() && may_go_on && self.node.served.borrow().known {
            return Ok(());
        }
        self.node.local.set_shields(true).await
    }

    async fn free_name(&self) -> anyhow::Result<()> {
        let leaving = self.node.state_dir.join(LOGOUT_FILE).exists();
        if self.restored.swap(false, Ordering::SeqCst) && !leaving {
            println!(
                "organismd: {}the tailnet no longer has the device of its machine's sealed copy; joining afresh as {}, with a new address",
                self.node.who,
                self.name()
            );
        }
        let shared = self.shared.upgrade().context("organismd is stopping")?;
        shared.free_name(&self.app, self.name()).await
    }

    /// The first pass closes the ports; until then the shields stay up.
    async fn joined(&self) -> anyhow::Result<()> {
        self.restored.store(false, Ordering::SeqCst);
        self.claim_state()
    }

    /// Serves, and keeps the sealed copy beside, which never holds that up.
    async fn keep(&self) -> anyhow::Result<()> {
        let kept = tokio::select! {
            biased;
            kept = self.keep_serving() => kept,
            () = self.keep_copied() => Ok(()),
        };
        // It has to join again, perhaps as another device.
        self.record_copy(MachineCopy::Pending, None);
        kept
    }

    /// Marks the sealed copy before the logout and clears it after: a host that
    /// restores it in between knows that the device may have to log out before
    /// the machine joins as another. No copy is made meanwhile.
    async fn giving_up(
        &self,
        logout: impl Future<Output = anyhow::Result<()>> + Send,
    ) -> anyhow::Result<()> {
        let mut stored = self.copying.lock().await;
        *stored = None;
        let shared = self.shared.upgrade().context("organismd is stopping")?;
        let copies = shared.copies()?;
        let local = Identity::read(&self.node.state_dir, self.name()).ok();
        copies
            .retire(&self.app, self.created, local, |made| {
                self.remember_copies(made)
            })
            .await?;
        self.record_copy(MachineCopy::Pending, None);
        logout.await?;
        copies.clear(&self.app, self.created).await
    }

    /// The node's own error already says so.
    fn off_tailnet(&self, _error: &str) {}
}

impl Machine {
    /// Makes the sealed copy, and makes it again whenever the identity has
    /// changed, retrying with backoff. Never returns.
    async fn keep_copied(&self) {
        let Some(shared) = self.shared.upgrade() else {
            return std::future::pending().await;
        };
        let Some(copies) = shared.copies.get().filter(|copies| copies.made()) else {
            self.record_copy(MachineCopy::Unavailable, None);
            return std::future::pending().await;
        };
        let mut backoff = Backoff::default();
        let mut repeats = Repeats::default();
        loop {
            let delay = match self.copy_identity(copies).await {
                Ok(()) => {
                    backoff = Backoff::default();
                    repeats = Repeats::default();
                    self.record_copy(MachineCopy::Stored, None);
                    RECHECK_INTERVAL
                }
                Err(error) => {
                    let cause = format!("{error:#}");
                    let delay = backoff.delay(Duration::ZERO);
                    if repeats.report(&cause) {
                        eprintln!(
                            "organismd: {}its machine has no sealed copy of its identity: {cause}; retrying in {}s (failure {})",
                            self.node.who,
                            delay.as_secs_f64(),
                            repeats.count
                        );
                    }
                    self.record_copy(MachineCopy::Pending, Some(cause));
                    delay
                }
            };
            tokio::select! {
                () = tokio::time::sleep(delay) => {}
                () = self.relogged.notified() => {}
            }
        }
    }

    /// Makes the machine's present identity its copy, unless it is
    /// already.
    async fn copy_identity(&self, copies: &Copies) -> anyhow::Result<()> {
        let mut stored = self.copying.lock().await;
        if self.node.leaving.is_cancelled() {
            return std::future::pending().await;
        }
        // Else it would look like one to go on as.
        if self.node.logout_due() {
            bail!("the machine has yet to log out of the identity it gives up");
        }
        let identity = Identity::read(&self.node.state_dir, self.name())?;
        if stored.as_ref() == Some(&identity) {
            return Ok(());
        }
        copies
            .save(&self.app, self.created, &identity, |made| {
                self.remember_copies(made)
            })
            .await?;
        *stored = Some(identity);
        Ok(())
    }

    /// Records the digests of the copies this host made.
    fn remember_copies(&self, made: &[String]) -> anyhow::Result<()> {
        let path = self.node.state_dir.join(COPY_FILE);
        write_atomic(&path, json!(made).to_string().as_bytes())
    }

    fn record_copy(&self, copy: MachineCopy, error: Option<String>) {
        let next = (copy, error);
        let previous = std::mem::replace(&mut *self.copy.lock().unwrap(), next.clone());
        if previous != next {
            self.node.notify();
        }
    }

    /// Runs a pass whenever the target changes, retrying a failed one with
    /// backoff and checking a good one again now and then. Logs out and joins
    /// again without `writes`, which a drain needs in time.
    async fn keep_serving(&self) -> anyhow::Result<()> {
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
                Some(Ok(Next::Retag)) => {
                    let retagged = self.node.retag(self).await;
                    // It may have joined as another device in a failed one too.
                    self.relogged.notify_one();
                    match retagged {
                        Ok(()) => continue,
                        Err(error) if error.is::<super::Restart>() => return Err(error),
                        Err(error) => Err(error),
                    }
                }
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
}

impl Tailscaled {
    /// Sets the Apps with a machine: starts each that doesn't run yet, and
    /// has each serve its App's Primary Worker under its App's tags. One that
    /// has another name than it should is logged out first. A deleted App's
    /// that doesn't run is only listed, which keeps the ports it may lead to
    /// from others, until [`Self::remove_machine`].
    pub fn set_machines(self: &Arc<Self>, apps: AppMachines) {
        let mut machines = self.machines.lock().unwrap();
        if machines.closed {
            return;
        }
        machines.wanted.clone_from(&apps);
        for (app, wanted) in apps {
            self.place(&mut machines, &app, wanted, Looked::NotYet);
        }
    }

    /// Has the machine of `app` become what `wanted` says. One that doesn't run
    /// is first `looked` for among the sealed copies, listed meanwhile for its
    /// name and ports.
    fn place(
        self: &Arc<Self>,
        machines: &mut Machines,
        app: &str,
        wanted: AppMachine,
        looked: Looked,
    ) {
        let tags = (wanted.tags).unwrap_or_else(|| self.config.app_tags.clone());
        if let Some(machine) = machines.running.get(app) {
            if machine.fits(&wanted.name) {
                let started = machine.started();
                machine.set_tags(tags);
                machine.set_target(wanted.target);
                // What was to start it may have ended while its App was being
                // deleted, which then failed.
                if !started && !wanted.draining {
                    self.restore(machines, app);
                }
            } else if !wanted.draining {
                self.rename(machines, app);
            }
            return;
        }
        let state_dir = self.state_dir_of(app);
        if wanted.draining {
            if matches!(state_dir.try_exists(), Ok(false)) {
                return;
            }
        } else if remove_foreign_state(&state_dir, wanted.created).is_err() {
            // The restore tries it again, with backoff, and reports it.
            self.restore(machines, app);
            return;
        }
        // After a restart during a rename, the state is still the old name's.
        let name = state_owner(&state_dir).map_or_else(|| wanted.name.clone(), |owner| owner.name);
        let renamed = name != wanted.name;
        let machine = self.new_machine(app, name, tags, wanted.created);
        machines.running.insert(app.to_string(), machine.clone());
        if wanted.draining {
            return;
        }
        if looked == Looked::NotYet {
            self.restore(machines, app);
            return;
        }
        machine
            .restored
            .store(looked == Looked::Restored, Ordering::SeqCst);
        if renamed {
            self.rename(machines, app);
            return;
        }
        machine.set_target(wanted.target);
        machine.start();
    }

    /// Looks for the sealed copy of the machine of `app`, unless something else
    /// is under way for it, then has it run.
    fn restore(self: &Arc<Self>, machines: &mut Machines, app: &str) {
        self.ready(machines, app, |tailscaled, app| async move {
            tailscaled.restore_machine(&app).await;
        });
    }

    /// Runs `step` for the machine of `app`, unless one is under way.
    fn ready<F>(
        self: &Arc<Self>,
        machines: &mut Machines,
        app: &str,
        step: impl FnOnce(Arc<Self>, String) -> F,
    ) where
        F: Future<Output = ()> + Send + 'static,
    {
        if machines.readying.contains_key(app) {
            return;
        }
        let readying = Readying::default();
        let ended = readying.ended.clone();
        machines.readying.insert(app.to_string(), readying);
        let step = step(self.clone(), app.to_string());
        tokio::spawn(async move {
            tokio::select! {
                biased;
                () = ended.cancelled() => {}
                () = step => {}
            }
        });
    }

    /// Puts the identity of the machine of `app` back from its sealed copy, if
    /// it has one, then starts the machine. While the copy can't be read none
    /// starts: another device would take the place of the one it holds.
    async fn restore_machine(self: &Arc<Self>, app: &str) {
        let mut backoff = Backoff::default();
        let mut repeats = Repeats::default();
        let looked = loop {
            let found = {
                let leaving = self.leaving(app);
                let _leaving = leaving.lock().await;
                let wanted = {
                    let machines = self.machines.lock().unwrap();
                    (machines.wanted.get(app).cloned())
                        .filter(|wanted| !machines.closed && !wanted.draining)
                };
                let Some(wanted) = wanted else {
                    break Looked::NotYet;
                };
                self.bring_back(app, wanted.created).await
            };
            let error = match found {
                Ok(true) => break Looked::Restored,
                Ok(false) => break Looked::AsItWas,
                Err(error) => error,
            };
            self.hold_up(
                app,
                &mut backoff,
                &mut repeats,
                "restore the machine",
                &error,
            )
            .await;
        };
        self.readied(app, looked);
    }

    /// Has the state directory of `app`'s machine, which doesn't run, hold what
    /// its sealed copy says, unless this host made that copy or there is none.
    /// `tailscaled`'s file comes last, so that a start cut short does it again.
    /// Whether it wrote one. Hold [`Self::leaving`].
    async fn bring_back(&self, app: &str, created: u64) -> anyhow::Result<bool> {
        let state_dir = self.state_dir_of(app);
        remove_foreign_state(&state_dir, created)?;
        let local = state_dir.join(STATE_FILE).exists().then(|| Local {
            identity: state_owner(&state_dir)
                .and_then(|owner| Identity::read(&state_dir, &owner.name).ok()),
            made: copies_made(&state_dir),
        });
        let Found::Other {
            identity,
            leaving,
            digest,
        } = self.copies()?.look(app, created, local).await?
        else {
            return Ok(false);
        };
        let name = identity.name.clone();
        println!("organismd: App {app}: restoring its machine {name} from its sealed copy");
        remove_state(&state_dir)?;
        create_state_dir(&state_dir)?;
        write_atomic(&state_dir.join(PORTS_FILE), b"[]")?;
        write_atomic(
            &state_dir.join(COPY_FILE),
            json!([digest]).to_string().as_bytes(),
        )?;
        let owner = json!(StateOwner { created, name });
        write_atomic(&state_dir.join(APP_FILE), owner.to_string().as_bytes())?;
        if leaving {
            write_atomic(&state_dir.join(LOGOUT_FILE), LOGOUT_DUE)?;
        }
        write_atomic(&state_dir.join(STATE_FILE), &identity.state_file())?;
        Ok(true)
    }

    /// Records why the machine of `app` can't be readied yet, and waits.
    async fn hold_up(
        &self,
        app: &str,
        backoff: &mut Backoff,
        repeats: &mut Repeats,
        what: &str,
        error: &anyhow::Error,
    ) {
        let cause = format!("{error:#}");
        let delay = match self.machine(app) {
            Some(machine) => machine.node.retry(backoff, repeats, what, &cause),
            None => {
                let delay = backoff.delay(Duration::ZERO);
                if repeats.report(&cause) {
                    eprintln!(
                        "organismd: App {app}: {what}: {cause}; retrying in {}s",
                        delay.as_secs_f64()
                    );
                }
                delay
            }
        };
        if let Some(readying) = self.machines.lock().unwrap().readying.get_mut(app) {
            readying.error = Some(cause);
        }
        self.node.notify();
        tokio::time::sleep(delay).await;
    }

    /// Has the machine of `app`, now readied, become what its App wants.
    fn readied(self: &Arc<Self>, app: &str, looked: Looked) {
        {
            let mut machines = self.machines.lock().unwrap();
            machines.readying.remove(app);
            if !machines.closed
                && let Some(wanted) = machines.wanted.get(app).cloned()
            {
                // One listed for what it held, which its state now tells.
                if looked != Looked::NotYet
                    && (machines.running.get(app)).is_some_and(|machine| !machine.started())
                {
                    machines.running.remove(app);
                }
                self.place(&mut machines, app, wanted, looked);
            }
        }
        self.node.notify();
        // A name may be free for a Service that waited for it.
        self.services.send_modify(|_| {});
    }

    /// Has the machine of `app` leave the tailnet and come back under the name
    /// its record now gives it, unless that is under way.
    fn rename(self: &Arc<Self>, machines: &mut Machines, app: &str) {
        self.ready(machines, app, |tailscaled, app| async move {
            tailscaled.rename_machine(&app).await;
        });
    }

    /// Logs the machine of `app` out of its old name, retrying with backoff,
    /// then starts it under the new one. Until the old name is free no Service
    /// takes it, and until the machine has left nothing joins in its place. An
    /// App deleted meanwhile leaves the rest to its delete.
    async fn rename_machine(self: &Arc<Self>, app: &str) {
        let mut backoff = Backoff::default();
        let mut repeats = Repeats::default();
        loop {
            let left = {
                let leaving = self.leaving(app);
                let _leaving = leaving.lock().await;
                let Some(next) = self.successor(app) else {
                    break;
                };
                self.log_out(app, &next.name, next.created, Leaving::ToJoinAgain)
                    .await
            };
            let Err(error) = left else {
                break;
            };
            self.hold_up(
                app,
                &mut backoff,
                &mut repeats,
                "rename the machine",
                &error,
            )
            .await;
        }
        self.readied(app, Looked::NotYet);
    }

    /// What the machine of `app` should become, while it is another and the
    /// App is live.
    fn successor(&self, app: &str) -> Option<AppMachine> {
        let machines = self.machines.lock().unwrap();
        let wanted = machines.wanted.get(app)?;
        let fits = (machines.running.get(app)).is_some_and(|machine| machine.fits(&wanted.name));
        (!machines.closed && !wanted.draining && !fits).then(|| wanted.clone())
    }

    fn leaving(&self, app: &str) -> Arc<tokio::sync::Mutex<()>> {
        let mut machines = self.machines.lock().unwrap();
        machines.leaving.entry(app.to_string()).or_default().clone()
    }

    /// The name of every machine that is on the tailnet or joining it, one
    /// that is to leave it included.
    pub(super) fn machine_names(&self) -> BTreeSet<String> {
        (self.machines.lock().unwrap().running.values())
            .map(|machine| machine.name().to_string())
            .collect()
    }

    fn state_dir_of(&self, app: &str) -> PathBuf {
        machine_state_dir(&self.data_dir.join("apps").join(app))
    }

    fn new_machine(
        self: &Arc<Self>,
        app: &str,
        name: String,
        tags: Vec<String>,
        created: u64,
    ) -> Arc<Machine> {
        let state_dir = self.state_dir_of(app);
        // A machine without state never served anything. One that was only
        // looked for among the sealed copies has the empty list and no more.
        let known = matches!(state_dir.try_exists(), Ok(false))
            || matches!(state_dir.join(STATE_FILE).try_exists(), Ok(false))
                && Machine::recorded_ports(&state_dir).is_ok_and(|ports| ports.is_empty());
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
                refuses_own: Some(self.config.clone()),
                ephemeral: true,
                port: 0,
                portable: (self.copies.get()).is_some_and(Copies::made),
            },
            state_dir,
            self.node.account.clone(),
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
            app: app.to_string(),
            shared: Arc::downgrade(self),
            created,
            target: watch::channel(None).0,
            settled: Mutex::new((MachineState::Joining, Vec::new())),
            copy: Mutex::default(),
            copying: tokio::sync::Mutex::new(None),
            relogged: Notify::new(),
            restored: AtomicBool::new(false),
        };
        if known {
            // So an organismd that finds the state can tell it served nothing.
            let recorded = create_state_dir(&machine.node.state_dir)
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
    pub async fn remove_machine(
        self: &Arc<Self>,
        app: &str,
        name: &str,
        created: u64,
    ) -> anyhow::Result<()> {
        let leaving = self.leaving(app);
        let _leaving = leaving.lock().await;
        self.log_out(app, name, created, Leaving::ForGood).await?;
        // Else it would speak for, and hold up, an App created again.
        if let Some(readying) = self.machines.lock().unwrap().readying.remove(app) {
            readying.ended.cancel();
        }
        Ok(())
    }

    /// Logs the machine of `app` out of the tailnet and removes its state,
    /// for a delete or a rename: `name`, or the one its state says it has.
    /// Hold [`Self::leaving`].
    async fn log_out(
        self: &Arc<Self>,
        app: &str,
        name: &str,
        created: u64,
        leaving: Leaving,
    ) -> anyhow::Result<()> {
        let copies = self.copies()?;
        // Only its copy can log out a machine that last ran on another host.
        if leaving == Leaving::ForGood
            && !(self.machine(app)).is_some_and(|machine| machine.started())
        {
            self.bring_back(app, created).await?;
        }
        let Some(machine) = self.leaving_machine(app, name, created)? else {
            return copies.remove(app).await;
        };
        let name = machine.name();
        let left = machine.leave().await;
        // Listed until it has stopped, so a fence meanwhile kills it.
        machine.node.stop(async {}).await;
        left.with_context(|| format!("log App {app}'s machine {name} out of the tailnet"))?;
        if leaving == Leaving::ForGood {
            copies.remove(app).await?;
        }
        remove_state(&machine.node.state_dir)?;
        self.forget(&mut self.machines.lock().unwrap(), app);
        println!("organismd: App {app}: its machine {name} left the tailnet");
        Ok(())
    }

    /// The machine of `app` with a `tailscaled` to log out: the one that runs,
    /// or else one started on its state only to leave; `None` without state.
    fn leaving_machine(
        self: &Arc<Self>,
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
        let name = state_owner(&state_dir).map_or_else(|| name.to_string(), |owner| owner.name);
        let machine = self.new_machine(app, name, Vec::new(), created);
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
        let made = (self.copies.get()).is_some_and(Copies::made);
        let unknown = MachineView {
            copy: match made {
                true => MachineCopy::Pending,
                false => MachineCopy::Unavailable,
            },
            ..MachineView::unknown(name.to_string())
        };
        let readying = (self.machines.lock().unwrap().readying.get(app))
            .map(|readying| readying.error.clone());
        if let Some(error) = readying {
            return MachineView {
                url: url(None),
                state: match error {
                    Some(_) => MachineState::Error,
                    None => MachineState::Joining,
                },
                error,
                ..unknown
            };
        }
        let Some(machine) = self.machine(app) else {
            return MachineView {
                url: url(None),
                error: Some("waiting for organismd to restore the App".to_string()),
                ..unknown
            };
        };
        let (state, tags) = machine.settled.lock().unwrap().clone();
        let (copy, copy_error) = match made {
            true => machine.copy.lock().unwrap().clone(),
            false => (MachineCopy::Unavailable, None),
        };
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
            copy,
            copy_error,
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

/// Makes `state_dir` unless it exists, for organismd's user alone.
pub(super) fn create_state_dir(state_dir: &Path) -> anyhow::Result<()> {
    std::fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(state_dir)
        .with_context(|| format!("create {}", state_dir.display()))
}

/// What [`COPY_FILE`] in `state_dir` lists.
fn copies_made(state_dir: &Path) -> Vec<String> {
    let made = std::fs::read(state_dir.join(COPY_FILE)).unwrap_or_default();
    serde_json::from_slice(&made).unwrap_or_default()
}

/// Whose state `state_dir` holds, when it says so.
fn state_owner(state_dir: &Path) -> Option<StateOwner> {
    let owner = std::fs::read(state_dir.join(APP_FILE)).ok()?;
    serde_json::from_slice(&owner).ok()
}

/// Removes the state in `state_dir` unless it is that of the App numbered
/// `created`. An earlier App of the name can leave its state here when another
/// host finished its delete; the tailnet drops that device by itself.
fn remove_foreign_state(state_dir: &Path, created: u64) -> anyhow::Result<()> {
    if state_owner(state_dir).is_some_and(|owner| owner.created == created) {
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
