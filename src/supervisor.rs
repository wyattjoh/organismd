//! Keeps each App's Nodes running and tears them down with the App.

mod commit;

use std::collections::{BTreeMap, HashSet};
use std::net::{Ipv4Addr, SocketAddr, TcpListener};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

use anyhow::Context;
use serde::Serialize;

use crate::app::App;
use crate::bucket::Bucket;
use crate::celld::{Celld, Node, NodeSpec, log_line};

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
    data_dir: PathBuf,
    apps: Mutex<BTreeMap<String, Entry>>,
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
    pub fn new(celld: Celld, bucket: Bucket, bucket_name: String, data_dir: PathBuf) -> Self {
        Self {
            celld,
            bucket,
            bucket_name,
            data_dir,
            apps: Mutex::new(BTreeMap::new()),
            closing: AtomicBool::new(false),
            created: AtomicU64::new(0),
        }
    }

    /// Registers the App and starts its Nodes. They wait for the App's first
    /// Deployment.
    pub fn create(self: &Arc<Self>, app: App) -> Result<AppView, Error> {
        let app = app.validated().map_err(Error::Invalid)?;
        let mut apps = self.apps.lock().unwrap();
        if let Some(existing) = apps.get(&app.name) {
            return Err(Error::Conflict(if existing.deleting {
                format!("App {} is still being deleted", app.name)
            } else {
                format!("App {} already exists", app.name)
            }));
        }

        // A new App starts from nothing, even if an earlier App of the same
        // name left data behind.
        let app_dir = self.app_dir(&app.name);
        remove_dir(&app_dir).map_err(Error::Internal)?;
        let mut allocated = allocated_ports(&apps);
        let mut nodes = Vec::with_capacity(app.nodes);
        for index in 0..app.nodes {
            match self.spawn_node(&app, index, &mut allocated) {
                Ok(node) => nodes.push(Arc::new(node)),
                Err(error) => {
                    // Nothing was registered yet, so undo what did start.
                    let started = std::mem::take(&mut nodes);
                    tokio::spawn(async move {
                        futures::future::join_all(started.iter().map(|node| node.stop())).await;
                    });
                    return Err(Error::Internal(error));
                }
            }
        }
        let entry = Entry {
            app,
            nodes,
            deleting: false,
            created: self.created.fetch_add(1, Ordering::SeqCst),
            version: None,
            next_node: AtomicUsize::new(0),
            commit: Arc::default(),
        };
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

    /// Drains the App's Nodes, then deletes its data directories and Prefix.
    /// A Commit in progress finishes first, so nothing is removed while
    /// celld deploy writes; marking the App deleting refuses new Commits and
    /// ends the running one's wait for its Nodes.
    pub async fn delete(&self, name: &str) -> Result<(), Error> {
        let commit = {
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
            entry.commit.clone()
        };
        let _commit = commit.lock().await;
        // Read after the Commit ends: no Node is replaced once deleting is set.
        let nodes = self
            .apps
            .lock()
            .unwrap()
            .get(name)
            .map(|entry| entry.nodes.clone())
            .unwrap_or_default();
        futures::future::join_all(nodes.iter().map(|node| node.stop())).await;

        let removed = async {
            remove_dir(&self.app_dir(name))?;
            self.bucket
                .delete_prefix(name)
                .await
                .with_context(|| format!("delete Prefix {name}"))
        }
        .await;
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
                }
                Err(Error::Internal(error))
            }
        }
    }

    /// Drains every Node. Apps and their Prefixes are kept.
    pub async fn shutdown(&self) {
        let nodes: Vec<_> = {
            let apps = self.apps.lock().unwrap();
            self.closing.store(true, Ordering::SeqCst);
            apps.values()
                .flat_map(|entry| entry.nodes.clone())
                .collect()
        };
        futures::future::join_all(nodes.iter().map(|node| node.stop())).await;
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
            bucket: format!("{}/{}", self.bucket_name, app.name),
            public,
            data_dir: self.app_dir(&app.name).join("nodes").join(&name),
            name,
        })
    }
}

impl Entry {
    fn view(&self) -> AppView {
        AppView {
            name: self.app.name.clone(),
            hosts: self.app.hosts.clone(),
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
