//! The Organism at a glance: every App with the Version its Instances serve,
//! each Instance's readiness and cgroup figures, and organismd's own tailnet node.

use serde::Serialize;

use super::{AppView, Supervisor};
use crate::config::LimitsMode;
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
    /// Worker Access Commit/Artifact protocol supported by this daemon.
    pub worker_access_version: u32,
    /// Workerd Commit protocol supported by this daemon, independent of App health.
    pub workerd_commit_version: u32,
    /// Whether one native Workflow definition can have multiple binding names.
    pub workerd_workflow_aliases: bool,
    /// Whether providers can lower acknowledged Durable Object moves.
    pub workerd_durable_object_moves: bool,
    /// Whether a Commit can also acknowledge App settings.
    pub workerd_commit_settings: bool,
    /// Whether an App takes the `recordRequests` setting.
    pub workerd_record_requests: bool,
    /// Whether an App takes the `protect` setting.
    pub workerd_protect: bool,
    /// Whether an App takes the `storageWarnAtMb` setting.
    pub workerd_storage_warning: bool,
    /// Whether a Commit can name the git commit it was made from.
    pub workerd_commit_source: bool,
    /// Whether a Commit can declare the tailnet destinations of its App,
    /// which takes `tailscale.appMachines` and the Sandbox.
    pub workerd_commit_outbound: bool,
    pub apps: Vec<AppStatus>,
    /// organismd's tailnet node, read from `tailscaled` at request time.
    pub tailscale: TailscaleView,
    /// The public endpoint, Pingap and `cloudflared`.
    pub public: PublicView,
    /// How every Instance is confined.
    pub sandbox: SandboxView,
    /// Whether Instance memory is capped by cgroup v2.
    pub limits: LimitsView,
    /// Which bucket credentials Apps hold: the mode and its backend.
    pub storage_credentials: StorageView,
    /// The State reseal pass, and the stacks whose secrets to rotate, by
    /// name only.
    pub state_reseal: Option<ResealView>,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub struct LimitsView {
    pub mode: LimitsMode,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub struct AppStatus {
    #[serde(flatten)]
    pub app: AppView,
    /// Whether the App has a Version, every one of its Instances is ready and serves it, it is
    /// not stopped for a copy, and no Commit cut short is left to roll back.
    pub converged: bool,
}

impl Supervisor {
    /// Every App and its Instances, from organismd's own probes and cgroup
    /// samples.
    pub async fn status(&self) -> Status {
        let views: Vec<AppView> = (self.apps.lock().unwrap())
            .values()
            .map(|entry| entry.view())
            .collect();
        let tailscale = match &self.tailscale {
            Some(tailscale) => tailscale.view().await,
            None => TailscaleView::disabled(),
        };
        let apps = views
            .into_iter()
            .map(|view| self.with_service(view))
            .map(|app| {
                let converged = app.version.is_some()
                    && app.rollback_error.is_none()
                    && app.migration_error.is_none()
                    && app.copying.is_none()
                    && !app.instances.is_empty()
                    && app.instances.iter().all(|instance| {
                        instance.ready && Some(&instance.version) == app.version.as_ref()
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
            limits: LimitsView {
                mode: if self.cgroup_parent.is_some() {
                    LimitsMode::Cgroup
                } else {
                    LimitsMode::None
                },
            },
            worker_access_version: super::commit::WORKER_ACCESS_VERSION,
            workerd_commit_version: super::commit::WORKERD_COMMIT_VERSION,
            workerd_workflow_aliases: true,
            workerd_durable_object_moves: true,
            workerd_commit_settings: true,
            workerd_record_requests: true,
            workerd_protect: true,
            workerd_storage_warning: true,
            workerd_commit_source: true,
            workerd_commit_outbound: self.app_machines && self.sandbox.is_some(),
            storage_credentials: self.storage.credentials().view(),
            state_reseal,
        }
    }
}
