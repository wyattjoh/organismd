//! Staging Artifacts and Committing them to an App (ADR 0004): materialize
//! the Artifact, generate its `wrangler.json`, roll the App's workerd config
//! onto the App's Prefix, then reload every Instance until each serves the new Version.

mod candidate;
mod d1;
mod limits;
mod worker_access;
mod workerd_restore;
mod workerd_roll;
pub(super) use workerd_roll::RollChange;
mod workerd_secrets;

use std::collections::{HashMap, HashSet};
use std::sync::Arc;

use anyhow::{Context, anyhow};

use serde::{Deserialize, Serialize};
use serde_json::value::RawValue;

use super::{
    CONFIG_CACHE_BYTES, Deletion, Error, Supervisor, check_incarnation, deployed_scripts, exposure,
    keep_config, not_found,
};
use crate::access::{self, Scope};
use crate::app;
use crate::artifact::{self, Artifact};
use crate::registry::Deployed;
use crate::secrets::commit_sets::{SecretBindings, identity_required};
use crate::state::Authority;
use crate::tailscale::ServiceView;

pub(crate) use worker_access::VERSION as WORKER_ACCESS_VERSION;

/// The workerd Commit protocol advertised by this daemon at `GET /status`.
pub(super) const WORKERD_COMMIT_VERSION: u32 = 1;
pub use worker_access::WorkerAccess;
pub(super) use worker_access::gated as gated_access;

/// Legacy broker metadata, decoded only from pre-workerd Registry records.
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
    /// Whether this is the supplied router under [`ROUTER_SCRIPT`].
    pub router: bool,
    /// The Worker's own Tailscale Service, `svc:<script>`; `None` for none.
    pub service: Option<WorkerService>,
    /// The Worker's public hostnames; `None` for none.
    pub public: Option<WorkerPublic>,
    /// The Worker's compiled Access program and its summary.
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
/// script, the one `defaultScript` names as the primary Worker.
/// [`workerd_worker_scripts`] checks a Commit takes this shape.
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
    let primary = workers.iter().rposition(|worker| !worker.router);
    (workers.iter().enumerate()).map(move |(index, worker)| {
        // Every Worker but the router names its script in a Commit of
        // `workers`, and in a legacy record every Worker but its primary Worker
        // does; see `workerd_worker_scripts`.
        let own = worker.script.as_deref().unwrap_or_default();
        if Some(index) == router {
            (WorkerRole::Router, ROUTER_SCRIPT)
        } else if let Some(default) = commit.default_script.as_deref() {
            match own == default {
                true => (WorkerRole::Primary, own),
                false => (WorkerRole::Member, own),
            }
        } else if Some(index) == primary {
            // REGISTRY-COMPAT (ADR 0013).
            (WorkerRole::Primary, name)
        } else {
            (WorkerRole::Member, own)
        }
    })
}

/// The public fallback Worker's Artifact, for a validated workerd Commit.
fn commit_default_artifact(name: &str, commit: &Deployed) -> String {
    layout(name, commit)
        .zip(&commit.workers)
        .find_map(|((role, _), worker)| {
            (role == WorkerRole::Primary).then(|| worker.artifact.clone())
        })
        .expect("validated Commit has a default Worker")
}

/// Validate the native Commit's Worker layout and return the effective script names.
pub(super) fn workerd_worker_scripts<'a>(
    name: &'a str,
    commit: &'a Deployed,
) -> Result<Vec<&'a str>, Error> {
    let workers = &commit.workers;
    if workers.iter().any(|worker| worker.router) {
        return Err(Error::Invalid(
            "workers: a workerd App generates its own router; remove the router Artifact".into(),
        ));
    }
    // REGISTRY-COMPAT (ADR 0013): older Artifact lists have no `defaultScript`.
    let per_worker = commit.default_script.is_some();
    let field = if per_worker { "workers" } else { "artifacts" };
    let Some((primary, members)) = workers.split_last() else {
        return Err(Error::Invalid(format!(
            "{field}: a Commit takes at least one Worker Artifact"
        )));
    };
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
    let named = if per_worker {
        workers.as_slice()
    } else {
        members
    };
    let mut seen = HashSet::with_capacity(named.len());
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
        let primary_own = !per_worker && primary.script.as_deref() == Some(script);
        if !seen.insert(script) || primary_own {
            return Err(refused(&format!(
                "{script} names two Workers of this Commit"
            )));
        }
    }
    if let Some(default) = commit.default_script.as_deref()
        && !seen.contains(default)
    {
        return Err(Error::Invalid(format!(
            "defaultScript: {default} names no Worker of this Commit"
        )));
    }
    Ok(layout(name, commit).map(|(_, script)| script).collect())
}

/// A Commit's outcome.
pub struct Committed {
    pub version: String,
    pub artifact: String,
}

/// An Artifact's own config, as staged: its JSON, which takes the memory its
/// length says, where a parsed one takes several times that.
pub(super) type ArtifactConfig = RawValue;

/// The config of the Artifact an App's last Commit deployed.
pub struct CommittedConfig {
    pub version: Option<String>,
    /// `None` before any Commit, and when the Version was adopted from a legacy record.
    pub artifact: Option<String>,
    /// The Artifact's own config, without the vars its Commit added.
    pub config: Option<Arc<ArtifactConfig>>,
}

/// The part a Worker plays in its App's last Commit.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum WorkerRole {
    /// The Worker `defaultScript` names, which Hosts naming no Worker reach:
    /// its App's primary Worker (in a legacy record, the last Worker that isn't the
    /// router, deployed under the App's name).
    Primary,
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
    pub owner: Option<String>,
    pub managed_by: Option<crate::app::ManagedBy>,
    pub durable_object_classes: Vec<crate::app_config::ClassId>,
    /// In deploy order; empty before any Commit, when the Version was
    /// adopted from a legacy record, or for a record from before an App could have
    /// several Workers.
    pub workers: Vec<(WorkerView, Arc<ArtifactConfig>)>,
}

/// The Artifacts one operation has read, by id, each with the bytes it is
/// stored in, so each is read and held once however many Workers name it.
pub(super) type LoadedArtifacts = HashMap<String, (Arc<Artifact>, usize)>;

/// Whether a Commit's Artifacts are held to the size limit.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum CommitOrigin {
    /// Refused as soon as its Artifacts are over the limit.
    Requested,
    /// Deployed before, so never refused for its size.
    Recorded,
}

/// `artifacts`, one per Worker, each distinct one changed once by `change`
/// and still shared by the Workers that share it. `change` also gets the
/// index of the first of those Workers.
fn change_shared(
    artifacts: Vec<Arc<Artifact>>,
    change: impl Fn(usize, Artifact) -> Result<Artifact, Error>,
) -> Result<Vec<Arc<Artifact>>, Error> {
    let mut positions = HashMap::new();
    let mut distinct = Vec::new();
    let mut order = Vec::with_capacity(artifacts.len());
    for (index, artifact) in artifacts.into_iter().enumerate() {
        let position = *(positions.entry(Arc::as_ptr(&artifact))).or_insert(distinct.len());
        if position == distinct.len() {
            distinct.push((index, artifact));
        }
        order.push(position);
    }
    let changed = (distinct.into_iter())
        .map(|(index, artifact)| change(index, Arc::unwrap_or_clone(artifact)).map(Arc::new))
        .collect::<Result<Vec<_>, _>>()?;
    Ok((order.into_iter())
        .map(|position| changed[position].clone())
        .collect())
}

impl Supervisor {
    /// Stores the Artifact content-addressed in the bucket and returns its id.
    /// Refused if it presents a Stack lease that isn't live, and abandoned
    /// the moment that lease stops being live.
    pub async fn stage(&self, artifact: Artifact, authority: Authority) -> Result<String, Error> {
        artifact::limits::check(&artifact)
            .and_then(|()| artifact.validate())
            .map_err(Error::Invalid)?;
        self.check_assets(&artifact).await?;
        let id = artifact.id();
        let bytes = serde_json::to_vec(&artifact).context("encode the Artifact");
        let stored = async { self.bucket.put(&artifact::key(&id), bytes?).await };
        let what = format!("Artifact {id} was stored");
        authority
            .fence(&what, async {
                (stored.await)
                    .with_context(|| format!("store Artifact {id}"))
                    .map_err(Error::Internal)
            })
            .await?;
        Ok(id)
    }

    /// Builds and activates one App Config from its staged Workers. The
    /// App's Roll lock serializes Commit, restore, settings and DELETE. A
    /// Stack claim authorizes the Registry CAS, not a change after it fails.
    pub async fn commit(
        self: &Arc<Self>,
        name: &str,
        commit: Deployed,
        mut secrets: SecretBindings,
        settings: Option<crate::app::CommitSettings>,
        source: Option<crate::deploys::Source>,
        authority: Authority,
    ) -> Result<Committed, Error> {
        limits::check(&commit)?;
        let (lock, managed_by, created) = self.live_entry(name, |entry| {
            (
                entry.roll_lock.clone(),
                entry.managed_by.clone(),
                entry.created,
            )
        })?;
        let claimed = || authority.check_for(name, managed_by.as_ref());
        claimed().await?;
        secrets.retain(|_, bindings| !bindings.is_empty());
        if !secrets.is_empty() && self.sealer.as_ref().is_none() {
            return Err(Error::Conflict(identity_required()));
        }
        let _rolling = lock.lock().await;
        let (current, workerd) =
            self.live_entry(name, |entry| (entry.created, entry.is_workerd()))?;
        check_incarnation(name, created, current)?;
        if !workerd {
            return Err(Error::Conflict(super::legacy_refusal(name)));
        }
        let commit = exposure::checked(commit)?;
        self.commit_workerd(
            name,
            created,
            commit,
            workerd_roll::RollChange::Commit(&secrets, source),
            settings,
            &authority,
        )
        .await
    }

    /// Load the native Artifacts in Commit order, preflighting routing and
    /// refusing service bindings to Workers outside the Commit. An Artifact
    /// already in `loaded`, which gains the rest, isn't read again.
    pub(super) async fn load_workerd_workers(
        &self,
        name: &str,
        commit: &Deployed,
        origin: CommitOrigin,
        loaded: &mut LoadedArtifacts,
    ) -> Result<Vec<Arc<Artifact>>, Error> {
        worker_access::router_plan(name, commit, self.max_request_body_bytes)?;
        self.require_access_sandbox(commit)?;
        let scripts = workerd_worker_scripts(name, commit)?;
        let primary = (layout(name, commit).zip(&commit.workers))
            .find_map(|((role, _), worker)| (role == WorkerRole::Primary).then_some(worker))
            .expect("checked by workerd_worker_scripts");
        // Only a legacy record's Primary Worker, deployed under the App's
        // name, is reached by another script than its own (REGISTRY-COMPAT (ADR 0013)).
        let alias = (primary.script.as_deref()).filter(|_| commit.default_script.is_none());
        let mut artifacts = Vec::with_capacity(commit.workers.len());
        let mut total = 0;
        for worker in &commit.workers {
            let (artifact, bytes) = match loaded.get(&worker.artifact) {
                Some(artifact) => artifact.clone(),
                None => {
                    let (artifact, bytes) = self.load_artifact(&worker.artifact).await?;
                    let artifact = (Arc::new(artifact), bytes);
                    loaded.insert(worker.artifact.clone(), artifact.clone());
                    artifact
                }
            };
            total += bytes;
            if origin == CommitOrigin::Requested {
                limits::check_artifacts(total)?;
            }
            artifacts.push(artifact);
        }
        if let Some(script) = alias {
            artifacts = change_shared(artifacts, |_, artifact| {
                Ok(artifact.retarget_services(script, name))
            })?;
        }
        // The router is no Worker a service binding may reach.
        let own = commit.default_script.is_none();
        let field = if own { "artifacts" } else { "workers" };
        let deployed: HashSet<&str> = scripts.iter().copied().collect();
        let reachable = |target: &str| {
            (own && target == name) || (target != ROUTER_SCRIPT && deployed.contains(target))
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
        worker_access::reject_legacy_policy_vars(commit, &artifacts)?;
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

    /// Refuses a Commit that declares tailnet destinations nothing would
    /// hold its App to, or nothing could call. What a record already holds
    /// has no effect then instead (`outbound::declared_by`).
    fn require_outbound(&self, commit: &Deployed) -> Result<(), Error> {
        let why = if commit.outbound.is_empty() {
            return Ok(());
        } else if self.sandbox.is_none() {
            "it needs the Landlock sandbox (`sandbox.mode`), without which a Worker could go round the Outbound filter".to_string()
        } else if !self.app_machines {
            "it needs `tailscale.appMachines`, since the calls leave from the App's own machine"
                .to_string()
        } else {
            return Ok(());
        };
        Err(Error::Conflict(format!(
            "outbound: this Commit declares tailnet destinations, and {why}"
        )))
    }

    /// The config of the Artifact the App's last Commit deployed, read from
    /// the staged Artifact, without Commit vars or confidential bindings.
    /// Refused to a deploy token whose `scope` doesn't reach the App.
    pub async fn committed_config(
        &self,
        name: &str,
        scope: Option<&Scope>,
    ) -> Result<CommittedConfig, Error> {
        let (version, artifact, kept) = {
            let apps = self.apps.lock().unwrap();
            let entry = apps.get(name).ok_or_else(|| not_found(name))?;
            access::reach_app(scope, name, entry.managed_by.as_ref())?;
            (
                entry.version.clone(),
                entry.artifact.clone(),
                (entry.artifact.as_ref()).and_then(|id| entry.configs.get(id).cloned()),
            )
        };
        let Some(id) = artifact else {
            return Ok(CommittedConfig {
                version,
                artifact: None,
                config: None,
            });
        };
        let config = match kept {
            Some(config) => config,
            None => self.recorded_config(name, &id).await?,
        };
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
        let (version, owner, managed_by, durable_object_classes, views, mut configs) = {
            let apps = self.apps.lock().unwrap();
            let entry = apps.get(name).ok_or_else(|| not_found(name))?;
            access::reach_app(scope, name, entry.managed_by.as_ref())?;
            (
                entry.version.clone(),
                entry.app.owner.clone(),
                entry.managed_by.clone(),
                entry.class_keys.holders().collect(),
                entry.worker_views(),
                entry.configs.clone(),
            )
        };
        let mut workers = Vec::with_capacity(views.len());
        for view in views {
            let config = match configs.get(&view.artifact) {
                Some(config) => Arc::clone(config),
                None => {
                    let config = self.recorded_config(name, &view.artifact).await?;
                    configs.insert(view.artifact.clone(), config.clone());
                    config
                }
            };
            workers.push((view, config));
        }
        Ok(CommittedWorkers {
            version,
            owner,
            managed_by,
            durable_object_classes,
            workers,
        })
    }

    /// The config of `id`, an Artifact the App `name`'s record names, which
    /// must still be staged. Read from the bucket and kept, if there is room.
    async fn recorded_config(&self, name: &str, id: &str) -> Result<Arc<ArtifactConfig>, Error> {
        let config = match self.load_artifact(id).await {
            Ok((staged, _)) => Arc::<ArtifactConfig>::from(
                serde_json::value::to_raw_value(&staged.config).expect("a config serializes"),
            ),
            Err(Error::NotFound(why)) => {
                return Err(Error::Internal(anyhow!(
                    "App {name} recorded Artifact {id}, but {why}"
                )));
            }
            Err(failure) => return Err(failure),
        };
        let mut apps = self.apps.lock().unwrap();
        keep_config(&mut apps, name, id, &config, CONFIG_CACHE_BYTES);
        Ok(config)
    }

    /// The staged Artifact `id` and the bytes it is stored in.
    async fn load_artifact(&self, id: &str) -> Result<(Artifact, usize), Error> {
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
            .map(|artifact| (artifact, bytes.len()))
            .with_context(|| format!("decode Artifact {id}"))
            .map_err(Error::Internal)
    }
}
