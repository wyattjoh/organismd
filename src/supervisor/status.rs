//! The Organism at a glance: every App with the Version its Nodes serve,
//! what celld reports about each Node, and organismd's own tailnet node.

use std::sync::Arc;

use serde::Serialize;

use super::{AppView, Supervisor};
use crate::celld::Node;
use crate::celld::hydration::CellHydration;
use crate::public::PublicView;
use crate::sandbox::SandboxView;
use crate::state::ResealView;
use crate::storage::StorageView;
use crate::tailscale::TailscaleView;

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Status {
    /// The Organism's id, derived from its bucket.
    pub id: String,
    pub apps: Vec<AppStatus>,
    /// organismd's tailnet node, read from `tailscaled` at request time.
    pub tailscale: TailscaleView,
    /// The public endpoint, Pingap and `cloudflared`.
    pub public: PublicView,
    /// How every Node is confined.
    pub sandbox: SandboxView,
    /// Which bucket credentials Apps hold: the mode and its backend.
    pub storage_credentials: StorageView,
    /// The State reseal pass, and the stacks whose secrets to rotate, by
    /// name only.
    pub state_reseal: Option<ResealView>,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub struct AppStatus {
    #[serde(flatten)]
    pub app: AppView,
    /// Whether the App has a Version, every one of its Nodes serves it, and
    /// no Commit cut short is left to roll back.
    pub converged: bool,
}

/// A Node as celld's `GET /state` reports it.
#[derive(Serialize, Default)]
#[serde(rename_all = "camelCase")]
pub struct CelldView {
    pub owned_cells: Option<u64>,
    pub rss_bytes: Option<u64>,
    /// RSS less the allocator's slack, which celld sheds on against the
    /// Node's `memoryMb` ceiling.
    pub in_use_bytes: Option<u64>,
    /// CPU use in percent of one core.
    pub cpu_percent: Option<f64>,
    pub pressured: Option<bool>,
    pub memory_headroom: Option<bool>,
    /// Why celld is shedding cells, while it is.
    pub shedding: Option<String>,
    pub restoring: Option<u64>,
    pub activating: Option<u64>,
    pub capacity_waiting: Option<u64>,
    /// The Version of the Deployment the Node serves.
    pub version: Option<String>,
    /// Why celld's state couldn't be read.
    pub error: Option<String>,
    /// The Node's paged cells and their hydration, read from its lines, so
    /// listed even when its state can't be read.
    pub hydration: Vec<CellHydration>,
}

impl Supervisor {
    /// Every App and its Nodes, with each running Node's own report read
    /// from celld at once.
    pub async fn status(&self) -> Status {
        let (views, nodes): (Vec<AppView>, Vec<Vec<Arc<Node>>>) = (self.apps.lock().unwrap())
            .values()
            .map(|entry| (entry.view(), entry.nodes().cloned().collect()))
            .unzip();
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
                    && app.rollback_error.is_none()
                    && !app.nodes.is_empty()
                    && app.nodes.iter().all(|node| {
                        node.running
                            && node.celld.as_ref().and_then(|celld| celld.version.as_ref())
                                == app.version.as_ref()
                    });
                AppStatus { app, converged }
            })
            .collect::<Vec<AppStatus>>();
        let state_reseal = self.reseal.as_ref().map(|reseal| {
            let mut view = reseal.view();
            for rotate in &mut view.rotate {
                rotate.apps = (apps.iter())
                    .filter(|app| {
                        app.app
                            .managed_by
                            .as_ref()
                            .is_some_and(|by| by.stack == rotate.stack && by.stage == rotate.stage)
                    })
                    .map(|app| app.app.name.clone())
                    .collect();
            }
            view
        });
        Status {
            id: self.organism_id.clone(),
            apps,
            tailscale,
            public: match &self.public {
                Some(public) => public.view(),
                None => PublicView::disabled(),
            },
            sandbox: self.sandbox_view,
            storage_credentials: self.celld.credentials().view(),
            state_reseal,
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
            in_use_bytes: state.in_use_bytes,
            cpu_percent: state.cpu_percent,
            pressured: state.pressured,
            memory_headroom: state.memory_headroom,
            shedding: state.shedding,
            restoring: state.restoring,
            activating: state.activating,
            capacity_waiting: state.capacity_waiting,
            version: state.version,
            error: None,
            hydration: node.hydration(state.residents.as_ref()),
        },
        Err(error) => CelldView {
            error: Some(format!("{error:#}")),
            hydration: node.hydration(None),
            ..CelldView::default()
        },
    }
}
