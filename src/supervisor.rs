//! Keeps each App's Nodes running and tears them down with the App.

mod commit;

use std::collections::{BTreeMap, HashSet};
use std::net::{Ipv4Addr, SocketAddr, TcpListener};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

use anyhow::Context;
use serde::Serialize;
use tokio::process::Child;
use tokio::sync::watch;

use crate::app::App;
use crate::bucket::Bucket;
use crate::celld::{Celld, Node, NodeSpec, log_line};
use crate::registry::{Record, Registry};

/// How often a Node whose public port was taken is moved to a new one before
/// organismd gives up on it.
const PORT_COLLISION_RESTARTS: u32 = 3;

pub enum Error {
    Invalid(String),
    NotFound(String),
    Conflict(String),
    Internal(anyhow::Error),
}

pub struct Supervisor {
    celld: Celld,
    bucket: Bucket,
    bucket_name: String,
    /// The Organism's id, derived from its bucket.
    organism_id: String,
    data_dir: PathBuf,
    registry: Registry,
    apps: Mutex<BTreeMap<String, Entry>>,
    /// Held across a create's Registry write, so no two creates of one name
    /// both write their record.
    creating: tokio::sync::Mutex<()>,
    /// Set, under the `apps` lock, once organismd starts stopping; no Node is
    /// restarted after that.
    closing: AtomicBool,
    /// Numbers Apps in the order they were created, so the newest claim on a
    /// Host wins.
    created: AtomicU64,
}

struct Entry {
    app: App,
    nodes: Vec<Arc<Node>>,
    deleting: bool,
    created: u64,
    /// The Version of the App's last Commit.
    version: Option<String>,
    /// Ingress's round-robin position among the App's healthy Nodes.
    next_node: AtomicUsize,
    /// Held for the whole of a Commit, so Commits to one App never overlap.
    commit: Arc<tokio::sync::Mutex<()>>,
    /// Tells the App's running operator commands to stop; each holds a
    /// receiver until its process is reaped.
    operators: watch::Sender<bool>,
}

/// A running celld operator command. Deleting its App kills it, and waits
/// until this is dropped before removing the Prefix.
pub struct Operator {
    pub child: Child,
    /// Flips to `true` when the App is being deleted.
    pub cancelled: watch::Receiver<bool>,
}

/// Where Ingress sends a request for one Host.
pub enum Route {
    /// No App claims the Host.
    Unknown,
    /// The App claiming the Host has no healthy Node.
    Unavailable(String),
    Node(SocketAddr),
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub struct AppView {
    pub name: String,
    pub hosts: Vec<String>,
    /// Whoever created the App, as its create named them.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub owner: Option<String>,
    pub deleting: bool,
    /// The Version of the App's last Commit.
    pub version: Option<String>,
    pub nodes: Vec<NodeView>,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub struct NodeView {
    pub name: String,
    pub id: String,
    pub pid: u32,
    pub public_port: u16,
    /// Unknown until celld announces it, which it does once the App has a
    /// Deployment.
    pub internal_port: Option<u16>,
    pub running: bool,
    pub healthy: bool,
    pub exit_code: Option<i32>,
    pub error: Option<String>,
}

impl Supervisor {
    pub fn new(
        celld: Celld,
        bucket: Bucket,
        bucket_name: String,
        data_dir: PathBuf,
        registry: Registry,
    ) -> Self {
        Self {
            celld,
            bucket,
            bucket_name,
            organism_id: String::new(),
            data_dir,
            registry,
            apps: Mutex::new(BTreeMap::new()),
            creating: tokio::sync::Mutex::new(()),
            closing: AtomicBool::new(false),
            created: AtomicU64::new(0),
        }
    }

    /// Reports `id` as the Organism's id.
    pub fn with_organism_id(mut self, id: String) -> Self {
        self.organism_id = id;
        self
    }

    /// The Organism's id, derived from its bucket.
    pub fn organism_id(&self) -> &str {
        &self.organism_id
    }

    /// Records the App in the Registry and starts its Nodes. They wait for
    /// the App's first Deployment.
    pub async fn create(self: &Arc<Self>, app: App) -> Result<AppView, Error> {
        let app = app.validated().map_err(Error::Invalid)?;
        let _creating = self.creating.lock().await;
        self.refuse_while_closing()?;
        conflict(&self.apps.lock().unwrap(), &app.name)?;
        let record = Record {
            app,
            version: None,
            created: self.next_created(),
            deleting: false,
        };
        self.registry.put(&record).await.map_err(Error::Internal)?;
        let name = record.app.name.clone();
        let started = self.start(record, true);
        if started.is_err()
            && let Err(error) = self.registry.remove(&name).await
        {
            eprintln!("organismd: App {name} failed to start and stays in the Registry: {error:#}");
        }
        started
    }

    /// Starts the Nodes of every App the Registry holds, and finishes the
    /// delete of every App whose record is a tombstone. An App that fails to
    /// start is reported and skipped; it stays in the Registry. Stops once
    /// the Bucket lease's fence fires.
    pub async fn restore(self: &Arc<Self>, records: Vec<Record>) {
        // New Apps number above every restored one, so a Host claim still
        // goes to the App created last, whatever order the records list in.
        if let Some(newest) = records.iter().map(|record| record.created).max() {
            self.created.fetch_max(newest + 1, Ordering::SeqCst);
        }
        for record in records {
            if self.registry.fence().is_cancelled() {
                return;
            }
            let name = record.app.name.clone();
            if record.deleting {
                match self.finish_delete(&name).await {
                    Ok(()) => println!("organismd: finished deleting App {name}"),
                    Err(error) => {
                        eprintln!(
                            "organismd: could not finish deleting App {name}; delete it again: {error:#}"
                        );
                        // Without Nodes, so a retried delete can finish it.
                        let entry = Entry::new(record, Vec::new());
                        self.apps.lock().unwrap().insert(name, entry);
                    }
                }
                continue;
            }
            match self.start(record, false) {
                Ok(_) => println!("organismd: restored App {name}"),
                Err(error) => eprintln!(
                    "organismd: could not restore App {name}: {}",
                    error.message()
                ),
            }
        }
    }

    /// Starts the Nodes of the App its record names and tracks them. A
    /// `fresh` App starts from nothing; a restored one keeps its Nodes' data
    /// directories.
    fn start(self: &Arc<Self>, record: Record, fresh: bool) -> Result<AppView, Error> {
        let app = &record.app;
        let mut apps = self.apps.lock().unwrap();
        self.refuse_while_closing()?;
        conflict(&apps, &app.name)?;

        // A new App starts from nothing, even if an earlier App of the same
        // name left data behind.
        if fresh {
            remove_dir(&self.app_dir(&app.name)).map_err(Error::Internal)?;
        }
        let mut allocated = allocated_ports(&apps);
        let mut nodes = Vec::with_capacity(app.nodes);
        for index in 0..app.nodes {
            match self.spawn_node(app, index, &mut allocated) {
                Ok(node) => nodes.push(Arc::new(node)),
                Err(error) => {
                    // Nothing was registered, so nothing else would ever stop
                    // what did start. None of it served a Deployment yet, so
                    // it goes at once, with no drain.
                    for node in nodes {
                        node.kill_now();
                    }
                    return Err(Error::Internal(error));
                }
            }
        }
        let entry = Entry::new(record, nodes);
        let view = entry.view();
        for (index, node) in entry.nodes.iter().enumerate() {
            self.watch_port(entry.app.name.clone(), index, node.clone());
        }
        apps.insert(entry.app.name.clone(), entry);
        Ok(view)
    }

    pub fn get(&self, name: &str) -> Option<AppView> {
        self.apps.lock().unwrap().get(name).map(Entry::view)
    }

    pub fn list(&self) -> Vec<AppView> {
        self.apps
            .lock()
            .unwrap()
            .values()
            .map(Entry::view)
            .collect()
    }

    /// Picks the Node that serves the next request for `host`: the newest
    /// App claiming it wins, and its healthy Nodes take turns.
    pub fn route(&self, host: &str) -> Route {
        let apps = self.apps.lock().unwrap();
        let Some(entry) = apps
            .values()
            .filter(|entry| !entry.deleting && entry.app.hosts.iter().any(|claim| claim == host))
            .max_by_key(|entry| entry.created)
        else {
            return Route::Unknown;
        };
        let healthy: Vec<_> = entry.nodes.iter().filter(|node| node.healthy()).collect();
        if healthy.is_empty() {
            return Route::Unavailable(entry.app.name.clone());
        }
        let turn = entry.next_node.fetch_add(1, Ordering::Relaxed);
        Route::Node(healthy[turn % healthy.len()].public)
    }

    /// Every running Node of every App.
    pub fn nodes(&self) -> Vec<Arc<Node>> {
        self.apps
            .lock()
            .unwrap()
            .values()
            .flat_map(|entry| entry.nodes.iter().filter(|node| node.running()).cloned())
            .collect()
    }

    /// Kills and reaps the App's operator commands, marks the App deleted in
    /// the Registry, drains its Nodes, then deletes its data directories,
    /// Prefix, and record. A Commit in progress finishes first, so nothing is
    /// removed while celld deploy writes; marking the App deleting refuses
    /// new Commits and operator commands, and ends the running Commit's wait
    /// for its Nodes.
    pub async fn delete(&self, name: &str) -> Result<(), Error> {
        let (commit, operators) = {
            let mut apps = self.apps.lock().unwrap();
            let entry = apps
                .get_mut(name)
                .ok_or_else(|| Error::NotFound(format!("App {name} does not exist")))?;
            if entry.deleting {
                return Err(Error::Conflict(format!(
                    "App {name} is already being deleted"
                )));
            }
            entry.deleting = true;
            entry.operators.send_replace(true);
            (entry.commit.clone(), entry.operators.clone())
        };
        let (_commit, ()) = tokio::join!(commit.lock(), operators.closed());
        // Read after the Commit ends: no Node is replaced once deleting is set.
        let Some((record, nodes)) = self
            .apps
            .lock()
            .unwrap()
            .get(name)
            .map(|entry| (entry.record(), entry.nodes.clone()))
        else {
            return Err(Error::NotFound(format!("App {name} does not exist")));
        };
        // First, so a daemon that dies part-way finishes the delete when it
        // restarts rather than restoring the App against a partial Prefix.
        let tombstone = Record {
            deleting: true,
            ..record
        };
        if let Err(error) = self.registry.put(&tombstone).await {
            if let Some(entry) = self.apps.lock().unwrap().get_mut(name) {
                entry.deleting = false;
                entry.operators.send_replace(false);
            }
            return Err(Error::Internal(error));
        }
        futures::future::join_all(nodes.iter().map(|node| node.stop())).await;

        let removed = self.finish_delete(name).await;
        let mut apps = self.apps.lock().unwrap();
        match removed {
            Ok(_) => {
                apps.remove(name);
                Ok(())
            }
            Err(error) => {
                // The Nodes are stopped; a retried delete finishes the job.
                if let Some(entry) = apps.get_mut(name) {
                    entry.deleting = false;
                    entry.operators.send_replace(false);
                }
                Err(Error::Internal(error))
            }
        }
    }

    /// Deletes a stopped App's data directories, Prefix, and, last, its
    /// record, so an interrupted delete leaves an App to delete again rather
    /// than an orphaned Prefix.
    async fn finish_delete(&self, name: &str) -> anyhow::Result<()> {
        remove_dir(&self.app_dir(name))?;
        self.bucket
            .delete_prefix(name)
            .await
            .with_context(|| format!("delete Prefix {name}"))?;
        self.registry.remove(name).await
    }

    /// Starts a celld operator command against the App's Fleet.
    pub fn operator(&self, name: &str, args: &[String]) -> Result<Operator, Error> {
        crate::celld::check_operator_args(args).map_err(Error::Invalid)?;
        let apps = self.apps.lock().unwrap();
        // Under the lock `close` sets it with, so a command either starts
        // before a fence cancels every App's commands or not at all.
        self.refuse_while_closing()?;
        let entry = apps
            .get(name)
            .ok_or_else(|| Error::NotFound(format!("App {name} does not exist")))?;
        if entry.deleting {
            return Err(Error::Conflict(format!("App {name} is being deleted")));
        }
        let child = self
            .celld
            .operator(&self.fleet_bucket(name), args)
            .map_err(Error::Internal)?;
        Ok(Operator {
            child,
            cancelled: entry.operators.subscribe(),
        })
    }

    /// Drains every Node. Apps and their Prefixes are kept.
    pub async fn shutdown(&self) {
        let nodes = self.close();
        futures::future::join_all(nodes.iter().map(|node| node.stop())).await;
    }

    /// Kills every Node of every App at once, with no drain, for when
    /// organismd no longer owns the bucket and must stop writing to it.
    pub async fn kill(&self) {
        let nodes = self.close();
        // Operator commands carry the bucket credentials, so they die with
        // the Nodes rather than outlive the lease.
        let operators = self.cancel_operators();
        tokio::join!(
            futures::future::join_all(nodes.iter().map(|node| node.kill())),
            futures::future::join_all(operators.iter().map(|operators| operators.closed())),
        );
    }

    /// Tells every App's operator commands to stop, and returns the senders
    /// whose `closed` resolves once each command is reaped.
    fn cancel_operators(&self) -> Vec<watch::Sender<bool>> {
        let apps = self.apps.lock().unwrap();
        apps.values()
            .map(|entry| {
                entry.operators.send_replace(true);
                entry.operators.clone()
            })
            .collect()
    }

    /// Stops organismd from starting any Node, and returns every Node.
    fn close(&self) -> Vec<Arc<Node>> {
        let apps = self.apps.lock().unwrap();
        self.closing.store(true, Ordering::SeqCst);
        apps.values()
            .flat_map(|entry| entry.nodes.clone())
            .collect()
    }

    fn refuse_while_closing(&self) -> Result<(), Error> {
        match self.closing.load(Ordering::SeqCst) {
            true => Err(Error::Conflict("organismd is stopping".to_string())),
            false => Ok(()),
        }
    }

    fn next_created(&self) -> u64 {
        self.created.fetch_add(1, Ordering::SeqCst)
    }

    /// celld binds its public port only once the App has a Deployment, so a
    /// process outside organismd can take the port first. When that makes
    /// the Node exit, move it to a new port, up to a small cap.
    fn watch_port(self: &Arc<Self>, app: String, index: usize, node: Arc<Node>) {
        let supervisor = Arc::downgrade(self);
        tokio::spawn(async move {
            let mut node = node;
            for restart in 1.. {
                node.exited().await;
                if !node.lost_public_port() {
                    return;
                }
                let Some(supervisor) = supervisor.upgrade() else {
                    return;
                };
                let mut apps = supervisor.apps.lock().unwrap();
                // Deleting or stopping owns the Node from here on; a Node
                // started now would escape their drain.
                if supervisor.closing.load(Ordering::SeqCst) {
                    return;
                }
                if !apps.get(&app).is_some_and(|entry| !entry.deleting) {
                    return;
                }
                if restart > PORT_COLLISION_RESTARTS {
                    let failure = node.failure().unwrap_or_default();
                    node.set_failure(format!(
                        "{failure}; gave up after {PORT_COLLISION_RESTARTS} restarts on new ports"
                    ));
                    return;
                }
                let mut allocated = allocated_ports(&apps);
                let entry = apps.get_mut(&app).expect("checked above");
                let prefix = format!("[{app}/{}]", node.name);
                match supervisor.spawn_node(&entry.app, index, &mut allocated) {
                    Ok(replacement) => {
                        log_line(
                            false,
                            &prefix,
                            &format!(
                                "organism: restarted on public port {} ({restart}/{PORT_COLLISION_RESTARTS})",
                                replacement.public
                            ),
                        );
                        let replacement = Arc::new(replacement);
                        entry.nodes[index] = replacement.clone();
                        node = replacement;
                    }
                    Err(error) => {
                        node.set_failure(format!("restart on a new port failed: {error:#}"));
                        return;
                    }
                }
            }
        });
    }

    /// The App's Fleet as celld names it: `<bucket>/<prefix>`.
    fn fleet_bucket(&self, app: &str) -> String {
        format!("{}/{app}", self.bucket_name)
    }

    fn app_dir(&self, app: &str) -> PathBuf {
        self.data_dir.join("apps").join(app)
    }

    fn spawn_node(
        &self,
        app: &App,
        index: usize,
        allocated: &mut HashSet<u16>,
    ) -> anyhow::Result<Node> {
        let name = index.to_string();
        let public = free_loopback_port(allocated)?;
        allocated.insert(public.port());
        self.celld.spawn(NodeSpec {
            app: app.name.clone(),
            // Stable across restarts, so celld can reload cleanly, and unique
            // across Apps sharing the host.
            id: format!("{}.{name}", app.name),
            bucket: self.fleet_bucket(&app.name),
            public,
            data_dir: self.app_dir(&app.name).join("nodes").join(&name),
            name,
        })
    }
}

impl Error {
    pub fn message(&self) -> String {
        match self {
            Self::Invalid(message) | Self::NotFound(message) | Self::Conflict(message) => {
                message.clone()
            }
            Self::Internal(error) => format!("{error:#}"),
        }
    }
}

/// Refuses a name an App, even one still being deleted, already holds.
fn conflict(apps: &BTreeMap<String, Entry>, name: &str) -> Result<(), Error> {
    match apps.get(name) {
        None => Ok(()),
        Some(existing) if existing.deleting => Err(Error::Conflict(format!(
            "App {name} is still being deleted"
        ))),
        Some(_) => Err(Error::Conflict(format!("App {name} already exists"))),
    }
}

impl Entry {
    fn new(record: Record, nodes: Vec<Arc<Node>>) -> Self {
        Self {
            app: record.app,
            nodes,
            deleting: false,
            created: record.created,
            version: record.version,
            next_node: AtomicUsize::new(0),
            commit: Arc::default(),
            operators: watch::Sender::new(false),
        }
    }

    /// The App's Registry record.
    fn record(&self) -> Record {
        Record {
            app: self.app.clone(),
            version: self.version.clone(),
            created: self.created,
            deleting: false,
        }
    }

    fn view(&self) -> AppView {
        AppView {
            name: self.app.name.clone(),
            hosts: self.app.hosts.clone(),
            owner: self.app.owner.clone(),
            deleting: self.deleting,
            version: self.version.clone(),
            nodes: self
                .nodes
                .iter()
                .map(|node| NodeView {
                    name: node.name.clone(),
                    id: node.id.clone(),
                    pid: node.pid,
                    public_port: node.public.port(),
                    internal_port: node.internal().map(|address| address.port()),
                    running: node.running(),
                    healthy: node.healthy(),
                    exit_code: node.exit_code(),
                    error: node.failure(),
                })
                .collect(),
        }
    }
}

/// Every public port a Node holds, including the Nodes of an App being
/// deleted, until its entry is gone.
fn allocated_ports(apps: &BTreeMap<String, Entry>) -> HashSet<u16> {
    apps.values()
        .flat_map(|entry| entry.nodes.iter().map(|node| node.public.port()))
        .collect()
}

/// How many ports the kernel may offer that another Node already holds.
const PORT_ATTEMPTS: usize = 64;

/// A loopback port that is free now and not held by any Node. celld only
/// binds its public listener after the first Deployment, so organismd picks
/// the port itself and must not hand the same one out twice meanwhile. A
/// process outside organismd can still take it first; `watch_port` then
/// moves the Node to a new one.
fn free_loopback_port(allocated: &HashSet<u16>) -> anyhow::Result<SocketAddr> {
    for _ in 0..PORT_ATTEMPTS {
        let listener =
            TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).context("pick a loopback port")?;
        let address = listener.local_addr()?;
        if !allocated.contains(&address.port()) {
            return Ok(address);
        }
    }
    anyhow::bail!("found no free loopback port after {PORT_ATTEMPTS} attempts")
}

fn remove_dir(dir: &std::path::Path) -> anyhow::Result<()> {
    match std::fs::remove_dir_all(dir) {
        Err(error) if error.kind() != std::io::ErrorKind::NotFound => {
            Err(error).with_context(|| format!("remove {}", dir.display()))
        }
        _ => Ok(()),
    }
}
