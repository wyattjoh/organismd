//! Staging Artifacts and Committing them to an App (ADR 0004): materialize
//! the Artifact, generate its `wrangler.json`, run `celld deploy` against the
//! App's Prefix, then reload every Node until each serves the new Version.

mod candidate;
mod worker_access;
mod workerd_restore;
mod workerd_roll;

use std::collections::BTreeMap;
use std::sync::Arc;

use anyhow::{Context, anyhow};

use serde::{Deserialize, Serialize};
use serde_json::Value;

use super::{
    Deletion, Error, Supervisor, check_incarnation, deployed_scripts, exposure, not_found,
};
use crate::access::{self, Scope};
use crate::app;
use crate::artifact::{self, Artifact};
use crate::registry::Deployed;
use crate::state::{self, Claim};
use crate::tailscale::ServiceView;

pub(crate) use worker_access::VERSION as WORKER_ACCESS_VERSION;
pub use worker_access::WorkerAccess;
pub(super) use worker_access::gated as gated_access;

/// A Commit's request for an App token: the vars the broker's URL and the
/// token go in.
#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct CommitSecrets {
    pub url_var: String,
    pub token_var: String,
}

/// The script an App's router deploys under, which no other Worker of the
/// App may take.
pub const ROUTER_SCRIPT: &str = "organism-router";

/// One Worker of a Commit: its staged Artifact, its own script name, and
/// where it is exposed, `{"artifact", "script", "service", "public"}`; or,
/// last, the App's router, `{"artifact", "router": true}`. A bare Artifact
/// id or `{"artifact", "script"}` alone is only read back from a legacy
/// record's `deployed` (see [`layout`]; REGISTRY-COMPAT (ADR 0013)).
#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(from = "WorkerEntry", into = "WorkerEntry")]
pub struct CommitWorker {
    pub artifact: String,
    pub script: Option<String>,
    /// Whether it is the App's router, which deploys last under
    /// [`ROUTER_SCRIPT`], so celld's selector ends on it and it dispatches
    /// each request to one of the App's Workers.
    pub router: bool,
    /// The Worker's own Tailscale Service, `svc:<script>`; `None` for none.
    pub service: Option<WorkerService>,
    /// The Worker's public hostnames; `None` for none.
    pub public: Option<WorkerPublic>,
    /// Program and capabilities expected in the router's policy table.
    pub access: Option<WorkerAccess>,
}

/// A Worker's own Tailscale Service settings.
#[derive(Clone, Debug, Default, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct WorkerService {
    /// The tags its service carries in place of the daemon's `serviceTags`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tags: Option<Vec<String>>,
}

/// A Worker's public hostnames, each one label under one of the
/// Organism's `public.domains`.
#[derive(Clone, Debug, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct WorkerPublic {
    pub hostnames: Vec<String>,
}

#[derive(Deserialize, Serialize)]
#[serde(untagged)]
enum WorkerEntry {
    Id(String),
    Named(NamedWorker),
    Router(RouterWorker),
    Exposed(ExposedWorker),
}

#[derive(Deserialize, Serialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct RouterWorker {
    artifact: String,
    router: bool,
}

#[derive(Deserialize, Serialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct NamedWorker {
    artifact: String,
    script: String,
}

#[derive(Deserialize, Serialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct ExposedWorker {
    artifact: String,
    script: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    service: Option<WorkerService>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    public: Option<WorkerPublic>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    access: Option<WorkerAccess>,
}

impl From<CommitWorker> for WorkerEntry {
    fn from(worker: CommitWorker) -> Self {
        match worker.script {
            _ if worker.router => Self::Router(RouterWorker {
                artifact: worker.artifact,
                router: true,
            }),
            None => Self::Id(worker.artifact),
            Some(script)
                if worker.service.is_none()
                    && worker.public.is_none()
                    && worker.access.is_none() =>
            {
                Self::Named(NamedWorker {
                    artifact: worker.artifact,
                    script,
                })
            }
            Some(script) => Self::Exposed(ExposedWorker {
                artifact: worker.artifact,
                script,
                service: worker.service,
                public: worker.public,
                access: worker.access,
            }),
        }
    }
}

impl From<WorkerEntry> for CommitWorker {
    fn from(entry: WorkerEntry) -> Self {
        let worker = |artifact, script| Self {
            artifact,
            script,
            router: false,
            service: None,
            public: None,
            access: None,
        };
        match entry {
            WorkerEntry::Id(artifact) => worker(artifact, None),
            WorkerEntry::Named(NamedWorker { artifact, script }) => worker(artifact, Some(script)),
            WorkerEntry::Router(RouterWorker { artifact, router }) => Self {
                router,
                ..worker(artifact, None)
            },
            WorkerEntry::Exposed(ExposedWorker {
                artifact,
                script,
                service,
                public,
                access,
            }) => Self {
                service,
                public,
                access,
                ..worker(artifact, Some(script))
            },
        }
    }
}

/// Where each Worker of `commit`, the App `name`'s Commit in deploy order,
/// deploys and the part it plays: the router, last when it carries the
/// router flag, under [`ROUTER_SCRIPT`]; every other Worker under its own
/// script, the one `defaultScript` names as the anchor.
/// [`worker_scripts`] checks a Commit takes this shape.
///
/// REGISTRY-COMPAT (ADR 0013) Legacy: a record's `deployed` from before per-Worker Commits has no
/// `defaultScript`. Its Primary Worker, the last but the router, deployed
/// under the App's name, which a rollback to it repeats, and its other
/// Workers under the scripts its App's service bindings reach them by. No
/// API request takes that shape any more.
fn layout<'a>(
    name: &'a str,
    commit: &'a Deployed,
) -> impl Iterator<Item = (WorkerRole, &'a str)> + 'a {
    let workers = &commit.workers;
    let router = (workers.len().checked_sub(1)).filter(|&last| workers[last].router);
    let anchor = workers.iter().rposition(|worker| !worker.router);
    (workers.iter().enumerate()).map(move |(index, worker)| {
        // Every Worker but the router names its script in a Commit of
        // `workers`, and in a legacy record every Worker but its anchor
        // does; see `worker_scripts`.
        let own = worker.script.as_deref().unwrap_or_default();
        if Some(index) == router {
            (WorkerRole::Router, ROUTER_SCRIPT)
        } else if let Some(default) = commit.default_script.as_deref() {
            match own == default {
                true => (WorkerRole::Anchor, own),
                false => (WorkerRole::Member, own),
            }
        } else if Some(index) == anchor {
            // REGISTRY-COMPAT (ADR 0013).
            (WorkerRole::Anchor, name)
        } else {
            (WorkerRole::Member, own)
        }
    })
}

/// Checks `commit`, the App `name`'s, and returns the script each of its
/// Workers deploys under, as [`layout`] places them: a Commit has an
/// anchor, a router only last, and a distinct, valid script for each
/// member. Every Worker but the router names its own script, and
/// `defaultScript` names one of them, the last unless a router follows; a
/// legacy record's `deployed` has no `defaultScript` and exposes no Worker
/// (see [`layout`]).
fn worker_scripts<'a>(name: &'a str, commit: &'a Deployed) -> Result<Vec<&'a str>, Error> {
    let workers = &commit.workers;
    // REGISTRY-COMPAT (ADR 0013): every `!per_worker` branch below checks a legacy record's
    // `deployed` for its rollback; remove them once no record has one.
    let per_worker = commit.default_script.is_some();
    let field = if per_worker { "workers" } else { "artifacts" };
    let (router, routed) = match workers.split_last() {
        Some((last, routed)) if last.router => (true, routed),
        _ => (false, workers.as_slice()),
    };
    let Some((anchor, members)) = routed.split_last() else {
        return Err(Error::Invalid(format!(
            "{field}: a Commit takes at least one Worker Artifact besides a router"
        )));
    };
    if let Some(index) = routed.iter().position(|worker| worker.router) {
        return Err(Error::Invalid(format!(
            "{field}[{index}]: only the last Worker of a Commit can be the App's router"
        )));
    }
    if router && name == ROUTER_SCRIPT {
        return Err(Error::Invalid(format!(
            "{field}: App {name} is named like the script its router deploys under; choose another App name"
        )));
    }
    if !per_worker
        && let Some(index) = (workers.iter()).position(|worker| {
            worker.service.is_some() || worker.public.is_some() || worker.access.is_some()
        })
    {
        return Err(Error::Invalid(format!(
            "artifacts[{index}]: only a Commit of workers sets a Worker's service, public hostnames or Access policy"
        )));
    }
    // Every Worker deploys under its own script, but a legacy record's
    // Primary Worker, which took the App's.
    let named = if per_worker { routed } else { members };
    let mut seen = Vec::with_capacity(named.len());
    for (index, worker) in named.iter().enumerate() {
        let Some(script) = worker.script.as_deref() else {
            return Err(Error::Invalid(match per_worker {
                true => format!("workers[{index}]: a Worker needs its own script name"),
                false => format!(
                    "artifacts[{index}]: a Co-hosted Worker needs the script name its App's service bindings reach it by"
                ),
            }));
        };
        let refused = |why: &str| Error::Invalid(format!("{field}[{index}].script: {why}"));
        if app::validate_name(script).is_err() {
            return Err(refused(&format!(
                "{script:?} is not a valid script name; use 1 to 63 lowercase letters, digits, or dashes, starting and ending with a letter or digit"
            )));
        }
        if !per_worker && script == name {
            return Err(refused(&format!(
                "{script} is the App's name, which its Primary Worker deploys under"
            )));
        }
        if script == ROUTER_SCRIPT {
            return Err(refused(&format!(
                "{script} is reserved for the App's router"
            )));
        }
        let anchor_own = !per_worker && anchor.script.as_deref() == Some(script);
        if seen.contains(&script) || anchor_own {
            return Err(refused(&format!(
                "{script} names two Workers of this Commit"
            )));
        }
        seen.push(script);
    }
    if let Some(default) = commit.default_script.as_deref() {
        if !seen.contains(&default) {
            return Err(Error::Invalid(format!(
                "defaultScript: {default} names no Worker of this Commit"
            )));
        }
        if !router && anchor.script.as_deref() != Some(default) {
            return Err(Error::Invalid(format!(
                "defaultScript: {default} must be the last Worker of a Commit without a router, which the App serves"
            )));
        }
    }
    Ok(layout(name, commit).map(|(_, script)| script).collect())
}

/// The script `commit`, the App `name`'s, ends on, which the Fleet's
/// selector names once it finishes: the router's, or else its default
/// script, or the App's name.
fn served_script<'a>(name: &'a str, commit: &'a Deployed) -> &'a str {
    match commit.workers.last() {
        Some(last) if last.router => ROUTER_SCRIPT,
        _ => commit.default_script.as_deref().unwrap_or(name),
    }
}

/// A Commit's outcome.
pub struct Committed {
    pub version: String,
    /// Revoking superseded App tokens failed; `POST
    /// /apps/{name}/tokens/cleanup` retries it.
    pub revoke_pending: bool,
}

/// The config of the Artifact an App's last Commit deployed.
pub struct CommittedConfig {
    pub version: Option<String>,
    /// `None` before any Commit, and when the Version was adopted from celld.
    pub artifact: Option<String>,
    /// The Artifact's own celld config, without the vars its Commit added.
    pub config: Option<serde_json::Map<String, Value>>,
}

/// The part a Worker plays in its App's last Commit.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum WorkerRole {
    /// The Worker `defaultScript` names, which Hosts naming no Worker reach:
    /// its App's anchor (in a legacy record, the last Worker that isn't the
    /// router, deployed under the App's name).
    Anchor,
    /// Any other member of the App, deployed under its own script name.
    Member,
    /// The App's router, last, deployed under [`ROUTER_SCRIPT`].
    Router,
}

/// One Worker of an App's last Commit, as the App's view lists it.
#[derive(Clone, Debug, Serialize)]
pub struct WorkerView {
    pub role: WorkerRole,
    /// The script the Worker deployed under.
    pub script: String,
    pub artifact: String,
    /// The Worker's own Tailscale Service.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub service: Option<WorkerServiceView>,
    /// The Worker's public hostnames.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub public: Option<WorkerPublicView>,
    /// Committed ingress policy metadata, not the caller's authorization.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub access: Option<WorkerAccessView>,
}

#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct WorkerAccessView {
    pub mode: &'static str,
    pub policy_count: usize,
    pub digest: String,
}

/// A Worker's own Tailscale Service in its App's view: the tags it sets,
/// and where the service stands while the App is live on a tailnet node.
#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct WorkerServiceView {
    #[serde(flatten)]
    pub service: Option<ServiceView>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tags: Option<Vec<String>>,
}

/// A Worker's public hostnames in its App's view, each with its URL while
/// the Organism serves public endpoints.
#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct WorkerPublicView {
    pub hostnames: Vec<String>,
    pub urls: Vec<String>,
}

/// The Workers of `commit`, the App `name`'s in deploy order, each with the
/// role and script [`layout`] gives it and where it is exposed.
pub fn worker_views(name: &str, commit: &Deployed) -> Vec<WorkerView> {
    (layout(name, commit).zip(&commit.workers))
        .map(|((role, script), worker)| WorkerView {
            role,
            script: script.to_string(),
            artifact: worker.artifact.clone(),
            service: (worker.service.as_ref()).map(|service| WorkerServiceView {
                service: None,
                tags: service.tags.clone(),
            }),
            public: (worker.public.as_ref()).map(|public| WorkerPublicView {
                hostnames: public.hostnames.clone(),
                urls: (public.hostnames.iter())
                    .map(|hostname| format!("https://{hostname}"))
                    .collect(),
            }),
            access: match role {
                WorkerRole::Router => None,
                _ => worker.access.as_ref().map(|access| WorkerAccessView {
                    mode: "tailnet",
                    policy_count: access.policy_count,
                    digest: access.digest.clone(),
                }),
            },
        })
        .collect()
}

/// The Workers an App's last Commit deployed, each with its staged config.
pub struct CommittedWorkers {
    pub version: Option<String>,
    /// In deploy order; empty before any Commit, when the Version was
    /// adopted from celld, or for a record from before an App could have
    /// several Workers.
    pub workers: Vec<(WorkerView, serde_json::Map<String, Value>)>,
}

/// `artifacts` with `vars` added to each one's own.
fn with_vars(
    artifacts: Vec<Artifact>,
    vars: &BTreeMap<String, String>,
) -> Result<Vec<Artifact>, Error> {
    (artifacts.into_iter())
        .map(|artifact| artifact.with_vars(vars))
        .collect::<Result<Vec<_>, _>>()
        .map_err(Error::Invalid)
}

impl Supervisor {
    /// Stores the Artifact content-addressed in the bucket and returns its id.
    /// Refused if it presents a Stack lease that isn't live, and abandoned
    /// the moment that lease stops being live.
    pub async fn stage(&self, artifact: Artifact, claim: Option<Claim>) -> Result<String, Error> {
        artifact.validate().map_err(Error::Invalid)?;
        self.check_assets(&artifact).await?;
        let id = artifact.id();
        let bytes = serde_json::to_vec(&artifact).context("encode the Artifact");
        let stored = async { self.bucket.put(&artifact::key(&id), bytes?).await };
        let what = format!("Artifact {id} was stored");
        state::fence(claim.as_ref(), &what, async {
            (stored.await)
                .with_context(|| format!("store Artifact {id}"))
                .map_err(Error::Internal)
        })
        .await?;
        Ok(id)
    }

    /// Deploys the staged Artifacts of `workers`, with `vars` added to each
    /// one's own, as the App's new Deployment and returns its Version once
    /// every Node serves it. `workers` is in deploy order, callees before
    /// callers: every other member, each under its own script name, then
    /// the anchor, under the App's name, and last the App's router,
    /// when it has one, under [`ROUTER_SCRIPT`]. The Fleet's selector ends on
    /// the last, which the App's Registry record names the Artifact of.
    /// A service binding reaching a legacy record's Primary Worker's own
    /// script name is pointed at the App's name, and one reaching a script
    /// outside the Commit is refused, since celld could load no Deployment for it.
    ///
    /// Between the first and last deploy of a Commit with more than one
    /// Worker the selector names one the App doesn't serve, another member
    /// or a routed App's anchor, so no Node of the App starts
    /// then ([`Self::hold_starts`]). Should a deploy fail meanwhile, the
    /// App's last good Commit is deployed again before they may
    /// ([`Self::roll_back`]), and the Commit fails with the deploy's error.
    ///
    /// With `secrets`, the Commit issues an App token for the Deployment and
    /// adds the broker's URL and the token as the vars it names. Once every
    /// Node serves the new Version, the tokens earlier Commits issued are
    /// revoked. All of it runs under the App's Commit lock, so no other
    /// Commit or cleanup interleaves; a Commit that fails revokes nothing,
    /// because its Deployment may be live.
    ///
    /// A Commit that presents a Stack lease needs it live, and held by the
    /// stack and stage that manage the App, when it arrives, before it
    /// issues an App token, again immediately before `celld deploy` starts,
    /// and again before it reports success. A started deploy runs to its end
    /// even if the lease is lost meanwhile: the Deployment is recorded as the
    /// App's and served, and the Commit answers 409.
    pub async fn commit(
        self: &Arc<Self>,
        name: &str,
        commit: Deployed,
        claim: Option<Claim>,
    ) -> Result<Committed, Error> {
        let (lock, managed_by, created) = self.live_entry(name, |entry| {
            (
                entry.roll_lock.clone(),
                entry.managed_by.clone(),
                entry.created,
            )
        })?;
        let claimed = || state::check_for(claim.as_ref(), name, managed_by.as_ref());
        claimed().await?;
        let _rolling = lock.lock().await;
        let (current, runtime) = self.live_entry(name, |entry| (entry.created, entry.runtime))?;
        check_incarnation(name, created, current)?;
        if runtime != Some(crate::registry::Runtime::Workerd) {
            return Err(Error::Conflict(format!(
                "App {name} is a legacy Registry record and requires the explicit INFRA-459 migration"
            )));
        }
        worker_scripts(name, &commit)?;
        self.require_access_sandbox(&commit)?;
        let commit = exposure::checked(commit)?;
        self.commit_workerd(name, created, commit, claim.as_ref())
            .await
    }

    /// Loads the staged Artifacts of `workers`, a Commit's in deploy order,
    /// pointing a service binding that reaches a legacy record's Primary
    /// Worker's script at the App's name, and refusing one that reaches a
    /// script the Commit doesn't deploy.
    async fn load_workers(&self, name: &str, commit: &Deployed) -> Result<Vec<Artifact>, Error> {
        self.require_access_sandbox(commit)?;
        let scripts = worker_scripts(name, commit)?;
        let anchor = (layout(name, commit).zip(&commit.workers))
            .find_map(|((role, _), worker)| (role == WorkerRole::Anchor).then_some(worker))
            .expect("checked by worker_scripts");
        // Only a legacy record's Primary Worker, deployed under the App's
        // name, is reached by another script than its own (REGISTRY-COMPAT (ADR 0013)).
        let alias = (anchor.script.as_deref()).filter(|_| commit.default_script.is_none());
        let mut artifacts = Vec::with_capacity(commit.workers.len());
        for worker in &commit.workers {
            let artifact = self.load_artifact(&worker.artifact).await?;
            self.check_container_memory(name, &artifact)?;
            artifacts.push(match alias {
                Some(script) => artifact.retarget_services(script, name),
                None => artifact,
            });
        }
        // The router is no Worker a service binding may reach.
        let own = commit.default_script.is_none();
        let field = if own { "artifacts" } else { "workers" };
        let reachable = |target: &str| {
            (own && target == name) || (target != ROUTER_SCRIPT && scripts.contains(&target))
        };
        for (script, artifact) in scripts.iter().zip(&artifacts) {
            let outside =
                (artifact.service_targets().into_iter()).find(|target| !reachable(target));
            if let Some(target) = outside {
                return Err(Error::Invalid(format!(
                    "{field}: Worker {script} has a service binding reaching {target}, which this Commit doesn't deploy"
                )));
            }
        }
        worker_access::check(name, commit, &artifacts)?;
        Ok(artifacts)
    }

    fn require_access_sandbox(&self, commit: &Deployed) -> Result<(), Error> {
        if gated_access(commit) && self.sandbox.is_none() {
            return Err(Error::Conflict(
                "Worker Access requires the Landlock sandbox".into(),
            ));
        }
        Ok(())
    }

    /// Revokes superseded managed broker tokens left over after migration.
    /// Legacy Apps may still depend on such tokens; only workerd Apps are safe.
    pub async fn clean_up_tokens(&self, name: &str, scope: Option<&Scope>) -> Result<usize, Error> {
        let (lock, created) = self.live_entry(name, |entry| {
            access::reach_app(scope, name, entry.managed_by.as_ref())
                .map(|()| (entry.roll_lock.clone(), entry.created))
        })??;
        let _rolling = lock.lock().await;
        self.live_entry(name, |entry| {
            check_incarnation(name, created, entry.created)?;
            if entry.runtime != Some(crate::registry::Runtime::Workerd) {
                return Err(Error::Conflict(format!(
                    "App {name} requires the explicit INFRA-459 migration"
                )));
            }
            Ok(())
        })??;
        self.require_broker()?;
        let held = self.broker_lock(name).await?;
        self.secrets
            .revoke_managed_but(&held, name, &[])
            .await
            .map_err(Error::Internal)
    }

    /// The config of the Artifact the App's last Commit deployed, read from
    /// the staged Artifact, so the vars that Commit added (an App token among
    /// them) are never part of it.
    /// Refused to a deploy token whose `scope` doesn't reach the App.
    pub async fn committed_config(
        &self,
        name: &str,
        scope: Option<&Scope>,
    ) -> Result<CommittedConfig, Error> {
        let (version, artifact) = {
            let apps = self.apps.lock().unwrap();
            let entry = apps.get(name).ok_or_else(|| not_found(name))?;
            access::reach_app(scope, name, entry.managed_by.as_ref())?;
            (entry.version.clone(), entry.artifact.clone())
        };
        let Some(id) = artifact else {
            return Ok(CommittedConfig {
                version,
                artifact: None,
                config: None,
            });
        };
        let config = self.recorded_config(name, &id).await?;
        Ok(CommittedConfig {
            version,
            artifact: Some(id),
            config: Some(config),
        })
    }

    /// Every Worker the App's last Commit deployed, in deploy order, each
    /// with its staged Artifact's config exactly as stored: not retargeted,
    /// and without the vars that Commit added.
    /// Refused to a deploy token whose `scope` doesn't reach the App.
    pub async fn committed_workers(
        &self,
        name: &str,
        scope: Option<&Scope>,
    ) -> Result<CommittedWorkers, Error> {
        let (version, views) = {
            let apps = self.apps.lock().unwrap();
            let entry = apps.get(name).ok_or_else(|| not_found(name))?;
            access::reach_app(scope, name, entry.managed_by.as_ref())?;
            (entry.version.clone(), entry.worker_views())
        };
        let mut workers = Vec::with_capacity(views.len());
        for view in views {
            let config = self.recorded_config(name, &view.artifact).await?;
            workers.push((view, config));
        }
        Ok(CommittedWorkers { version, workers })
    }

    /// The config of `id`, an Artifact the App `name`'s record names, which
    /// must still be staged.
    async fn recorded_config(
        &self,
        name: &str,
        id: &str,
    ) -> Result<serde_json::Map<String, Value>, Error> {
        match self.load_artifact(id).await {
            Ok(staged) => Ok(staged.config),
            Err(Error::NotFound(why)) => Err(Error::Internal(anyhow!(
                "App {name} recorded Artifact {id}, but {why}"
            ))),
            Err(failure) => Err(failure),
        }
    }

    async fn load_artifact(&self, id: &str) -> Result<Artifact, Error> {
        let not_staged = || Error::NotFound(format!("Artifact {id} is not staged"));
        if !artifact::valid_id(id) {
            return Err(not_staged());
        }
        let bytes = self
            .bucket
            .get(&artifact::key(id))
            .await
            .with_context(|| format!("read Artifact {id}"))
            .map_err(Error::Internal)?
            .ok_or_else(not_staged)?;
        serde_json::from_slice(&bytes)
            .with_context(|| format!("decode Artifact {id}"))
            .map_err(Error::Internal)
    }
}
