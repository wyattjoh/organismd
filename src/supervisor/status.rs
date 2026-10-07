//! The Organism at a glance: every App with the Version its Nodes serve,
//! what celld reports about each Node, and which App wins each Host that
//! more than one App claims, and organismd's own tailnet node.

use std::collections::BTreeSet;
use std::sync::Arc;

use serde::Serialize;

use super::{AppView, Supervisor, claimants};
use crate::celld::Node;
use crate::tailscale::TailscaleView;

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Status {
    /// The Organism's id, derived from its bucket.
    pub id: String,
    pub apps: Vec<AppStatus>,
    pub host_conflicts: Vec<HostConflict>,
    /// organismd's tailnet node, read from `tailscaled` at request time.
    pub tailscale: TailscaleView,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub struct AppStatus {
    #[serde(flatten)]
    pub app: AppView,
    /// Whether the App has a Version and every one of its Nodes serves it.
    pub converged: bool,
}

/// A Host more than one App claims.
#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub struct HostConflict {
    pub host: String,
    /// Every App claiming the Host, oldest first.
    pub apps: Vec<String>,
    /// The App Ingress routes the Host to: the newest claim.
    pub winner: String,
}

/// A Node as celld's `GET /state` reports it.
#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub struct CelldView {
    pub owned_cells: Option<u64>,
    pub rss_bytes: Option<u64>,
    /// The Version of the Deployment the Node serves.
    pub version: Option<String>,
    /// Why celld's state couldn't be read.
    pub error: Option<String>,
}

impl Supervisor {
    /// Every App and its Nodes, with each running Node's own report read
    /// from celld at once, and every contested Host.
    pub async fn status(&self) -> Status {
        let (views, nodes, host_conflicts) = {
            let apps = self.apps.lock().unwrap();
            let views: Vec<AppView> = apps.values().map(|entry| entry.view()).collect();
            let nodes: Vec<Option<Arc<Node>>> =
                apps.values().map(|entry| entry.node.clone()).collect();
            let hosts: BTreeSet<&str> = apps
                .values()
                .flat_map(|entry| entry.app.hosts.iter().map(String::as_str))
                .collect();
            let host_conflicts = hosts
                .into_iter()
                .filter_map(|host| {
                    let claimants = claimants(&apps, host);
                    (claimants.len() > 1).then(|| HostConflict {
                        host: host.to_string(),
                        apps: claimants
                            .iter()
                            .map(|entry| entry.app.name.clone())
                            .collect(),
                        winner: claimants.last().expect("claimed").app.name.clone(),
                    })
                })
                .collect();
            (views, nodes, host_conflicts)
        };
        let (reports, tailscale) = tokio::join!(
            futures::future::join_all(
                nodes
                    .iter()
                    .map(|nodes| futures::future::join_all(nodes.iter().map(|node| report(node)))),
            ),
            async {
                match &self.tailscale {
                    Some(tailscale) => tailscale.view().await,
                    None => TailscaleView::disabled(),
                }
            },
        );
        let apps = views
            .into_iter()
            .map(|view| self.with_service(view))
            .zip(reports)
            .map(|(mut app, reports)| {
                for (node, report) in app.nodes.iter_mut().zip(reports) {
                    node.celld = Some(report);
                }
                let converged = app.version.is_some()
                    && !app.nodes.is_empty()
                    && app.nodes.iter().all(|node| {
                        node.running
                            && node.celld.as_ref().and_then(|celld| celld.version.as_ref())
                                == app.version.as_ref()
                    });
                AppStatus { app, converged }
            })
            .collect();
        Status {
            id: self.organism_id.clone(),
            apps,
            host_conflicts,
            tailscale,
        }
    }
}

async fn report(node: &Node) -> CelldView {
    let state = match node.running() {
        true => node.state().await,
        false => Err(anyhow::anyhow!("the Node isn't running")),
    };
    match state {
        Ok(state) => CelldView {
            owned_cells: Some(state.owned_cells),
            rss_bytes: Some(state.rss_bytes),
            version: state.version,
            error: None,
        },
        Err(error) => CelldView {
            owned_cells: None,
            rss_bytes: None,
            version: None,
            error: Some(format!("{error:#}")),
        },
    }
}
