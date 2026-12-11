//! Staging Artifacts and Committing them to an App (ADR 0004): materialize
//! the Artifact, generate its `wrangler.json`, run `celld deploy` against the
//! App's Prefix, then reload every Node until each serves the new Version.

mod candidate;
mod worker_access;
mod workerd_restore;

use std::collections::{BTreeMap, HashSet};
use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::time::{Duration, Instant};

use anyhow::{Context, anyhow};

use serde::{Deserialize, Serialize};
use serde_json::Value;

use super::backoff::Backoff;
use super::{
    Deletion, Entry, Error, Supervisor, check_incarnation, cleanup_log_reason, deployed_scripts,
    exposure, held_starts, not_found,
};
use crate::access::{self, Scope};
use crate::app::{self, ManagedBy};
use crate::artifact::{self, Artifact};
use crate::celld::Shutdown;
use crate::lease;
use crate::log::log_line;
use crate::registry::{Deployed, Record};
use crate::secrets;
use crate::state::{self, Claim};
use crate::tailscale::ServiceView;

pub(crate) use worker_access::VERSION as WORKER_ACCESS_VERSION;
pub use worker_access::WorkerAccess;
pub(super) use worker_access::gated as gated_access;

fn rolls_required(name: &str) -> Error {
    Error::Conflict(format!(
        "App {name} already has a Commit; subsequent Commits require workerd Rolls (INFRA-448)"
    ))
}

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

/// What the Fleet's selector names.
struct Selector {
    version: String,
    prefix: String,
    /// The script celld deployed it as; older pointers omit it.
    script: Option<String>,
}

impl Selector {
    /// Whether it names a Worker a Commit of the App ends on, its router or
    /// its anchor, which deploys under the App's name, rather than another
    /// member.
    fn names_served(&self, name: &str) -> bool {
        (self.script.as_deref()).is_none_or(|script| script == name || script == ROUTER_SCRIPT)
    }
}

/// The Deployment celld serves for an App.
struct Served {
    version: String,
    /// The ids of the App tokens it carries.
    tokens: Vec<String>,
}

/// Collects the id of every App token anywhere in `value`, such as a
/// manifest's `plain_text` bindings.
fn collect_tokens(value: &Value, tokens: &mut Vec<String>) {
    match value {
        Value::String(text) if secrets::well_formed(text) => {
            if let Some((id, _)) = text.split_once('.') {
                tokens.push(id.to_string());
            }
        }
        Value::Array(items) => items.iter().for_each(|item| collect_tokens(item, tokens)),
        Value::Object(fields) => fields
            .values()
            .for_each(|field| collect_tokens(field, tokens)),
        _ => {}
    }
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

/// What an App's entry held before a Commit recorded itself, for a
/// rollback should its migrations fail.
struct Previous {
    version: Option<String>,
    artifact: Option<String>,
    deployed: Option<Deployed>,
    app: app::App,
    migration_error: Option<String>,
}

/// The D1 databases `commit`'s Workers, with their loaded `artifacts`,
/// give migrations for, one per database in deploy order. Two Workers
/// giving one database different migration files, contents or tracking
/// tables are refused, naming both (ADR 0020).
fn migrated_databases(
    name: &str,
    commit: &Deployed,
    artifacts: &[Artifact],
) -> Result<Vec<artifact::d1::Database>, Error> {
    let scripts = worker_scripts(name, commit)?;
    let mut databases: Vec<(&str, artifact::d1::Database)> = Vec::new();
    for (script, artifact) in scripts.into_iter().zip(artifacts) {
        for database in artifact.d1_databases() {
            match databases
                .iter()
                .find(|(_, seen)| seen.identity == database.identity)
            {
                Some((_, seen)) if seen.same_migrations(&database) => {}
                Some((first, seen)) => {
                    return Err(Error::Invalid(format!(
                        "workers: Workers {first} and {script} give D1 database {} different migrations (files, contents or migrations_table); a database has one schema history",
                        seen.name
                    )));
                }
                None => databases.push((script, database)),
            }
        }
    }
    Ok(databases
        .into_iter()
        .map(|(_, database)| database)
        .collect())
}

/// How long a Commit waits for every Node to serve the new Version. A first
/// Commit includes the Nodes noticing their first Deployment and starting it.
const CONVERGE_TIMEOUT: Duration = Duration::from_secs(90);
const CONVERGE_POLL: Duration = Duration::from_millis(500);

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
        let (lock, managed_by, created, committed_workerd) = self.live_entry(name, |entry| {
            (
                entry.commit.clone(),
                entry.managed_by.clone(),
                entry.created,
                entry.runtime == Some(crate::registry::Runtime::Workerd)
                    && entry.deployed.is_some(),
            )
        })?;
        let claimed = || state::check_for(claim.as_ref(), name, managed_by.as_ref());
        claimed().await?;
        // The saved Commit cannot change without a Roll. Refuse without
        // waiting for an in-flight crash restart to finish loading it.
        if committed_workerd {
            check_incarnation(name, created, self.live_entry(name, |entry| entry.created)?)?;
            return Err(rolls_required(name));
        }
        let _committing = lock.lock().await;
        // The App may have gone, or been deleted and created again, while
        // this Commit waited. The App it checked keeps its managers, and no
        // delete finishes while this Commit holds its lock.
        let (current, runtime, already_committed, waiting, guarded) =
            self.live_entry(name, |entry| {
                // Held starts leave the App without a Node until a Commit
                // deploys its last Worker, which this one may.
                let waiting = (entry.node.is_none() && held_starts(entry).is_none())
                    .then(|| entry.start_error.clone());
                let guarded = entry.access_commit_pending
                    || entry.deployed.as_ref().is_some_and(gated_access)
                    || gated_access(&commit);
                (
                    entry.created,
                    entry.runtime,
                    entry.deployed.is_some(),
                    waiting,
                    guarded,
                )
            })?;
        check_incarnation(name, created, current)?;
        if runtime.is_none() {
            return Err(Error::Conflict(format!(
                "App {name} is a legacy Registry record and requires the explicit INFRA-459 migration"
            )));
        }
        if already_committed {
            return Err(rolls_required(name));
        }
        worker_scripts(name, &commit)?;
        self.require_access_sandbox(&commit)?;
        let commit = exposure::checked(commit)?;
        if runtime == Some(crate::registry::Runtime::Workerd) {
            return self
                .commit_first_workerd(name, created, commit, claim.as_ref())
                .await;
        }
        let commit = &commit;
        let (workers, vars, secrets) = (&commit.workers, &commit.vars, commit.secrets.as_ref());
        // A restored App whose Node couldn't start has nothing to serve a
        // Deployment; refused before anything is issued or deployed.
        if let Some(error) = waiting {
            let why = error.unwrap_or_else(|| "it hasn't started yet".to_string());
            return Err(Error::Conflict(format!(
                "App {name} has no Node to serve a Commit: {why}"
            )));
        }

        let artifacts = self.load_workers(name, commit).await?;
        // Refused before any token is issued or deploy runs.
        let databases = migrated_databases(name, commit, &artifacts)?;
        // What the Commit drops stops being exposed before its first deploy;
        // what it adds is exposed once its record holds it.
        self.expose(name, commit)?;
        // A Worker the Commit adds may log as it loads, before the record
        // names it.
        self.live_entry(name, |entry| {
            let scripts = deployed_scripts(entry.deployed.iter().chain([commit]));
            entry.logs.set_scripts(scripts);
        })?;
        let version = async {
            let mut deployed_vars = vars.clone();
            if let Some(secrets) = secrets {
                for var in [&secrets.url_var, &secrets.token_var] {
                    if vars.contains_key(var) || secrets.url_var == secrets.token_var {
                        return Err(Error::Invalid(format!(
                            "secrets: the var {var} is set twice"
                        )));
                    }
                }
                self.add_token(
                    name,
                    secrets,
                    &mut deployed_vars,
                    claim.as_ref(),
                    managed_by.as_ref(),
                )
                .await?;
            }
            // Every Worker of the Deployment carries the same vars, the App token
            // among them, so the served Worker's manifest, which decides which
            // tokens stay live, carries every token another member uses.
            let artifacts = with_vars(artifacts, &deployed_vars)?;
            // Each `celld deploy` also points the Fleet's selector at the Worker it
            // deployed, so the one deployed last, the router or else the anchor,
            // is the one the App serves, and every other Worker is
            // reached through its own named pointer.
            let hold = guarded || workers.len() > 1;
            if hold {
                self.hold_starts(name).await?;
                if let Err(error) = self
                    .record_intent(name, served_script(name, commit), guarded)
                    .await
                {
                    if !guarded {
                        self.release_starts(name).await;
                    }
                    return Err(error);
                }
            }
            let deployed = self.deploy_all(name, commit, &artifacts, claim.as_ref());
            match deployed.await {
                Ok(version) => Ok(version),
                Err(failure) => {
                    if hold {
                        self.recover(name).await;
                    }
                    Err(failure)
                }
            }
        }
        .await;
        let version = match version {
            Ok(version) => version,
            Err(failure) => {
                self.exposed(name);
                let _ = self.live_entry(name, |entry| {
                    entry.logs.set_scripts(deployed_scripts(&entry.deployed));
                });
                return Err(failure);
            }
        };
        // The selector names the Worker the App serves again, so its Nodes may
        // start, even one held for a rollback this Commit made needless.
        if !guarded {
            self.release_starts(name).await;
        }

        // The Deployment is the App's now, whether or not every Node adopts it.
        // A record that can't be written fails the Commit: the Deployment
        // is live regardless, so nothing is revoked, and a restarted daemon
        // adopts the Version celld serves.
        let served = workers.last().expect("checked by worker_scripts");
        let (record, previous) = self.live_entry(name, |entry| {
            let previous = Previous {
                version: entry.version.clone(),
                artifact: entry.artifact.clone(),
                deployed: entry.deployed.clone(),
                app: entry.app.clone(),
                migration_error: entry.migration_error.clone(),
            };
            entry.version = Some(version.clone());
            entry.artifact = Some(served.artifact.clone());
            entry.deployed = Some(commit.clone());
            entry.logs.set_scripts(deployed_scripts(&entry.deployed));
            entry.exposing = None;
            // The App's legacy exposure settings gave way to its Workers'
            // (REGISTRY-COMPAT (ADR 0013)).
            entry.app.tailscale = None;
            entry.app.public = None;
            entry.app.worker_services.clear();
            let mut record = entry.record();
            if guarded {
                record.committing = None;
                record.access_commit_pending = false;
                record.rolling_back = false;
            }
            (record, previous)
        })?;
        self.publish_services();
        self.changed.notify_one();
        let mut recorded = self
            .write_record(&record, None, record.clone())
            .await
            .map(|_| ());
        if guarded {
            // Never clear the durable fence or start a Node while only the
            // selector, not the matching gated Commit, is recorded.
            recorded?;
            self.release_starts(name).await;
            recorded = Ok(());
        }
        // celld's `POST /reload` always rebuilds the Deployment graph, even
        // when the anchor's Version is unchanged, so a Commit that changed
        // only another member reaches every Node too.
        if let Err(failure) = self.converge(name, &version).await {
            // Its migrations are never attempted; the App says so until a
            // Commit's migrations succeed (ADR 0020).
            if !databases.is_empty() {
                let error = format!(
                    "the D1 migrations of App {name}'s Version {version} were not applied, since not every Node served it: {}; the next Commit applies them",
                    failure.message()
                );
                self.record_migration_error(name, Some(error)).await;
            }
            return Err(failure);
        }
        self.changed.notify_one();
        // Once every Node serves the new Deployment, which hosts its
        // databases (ADR 0020). Only migrations that succeed clear the
        // App's migration error.
        match self.migrate(name, &databases).await {
            Ok(()) => self.record_migration_error(name, None).await,
            Err(failure) => {
                return Err(self
                    .migration_failed(name, &version, failure, previous)
                    .await);
            }
        }
        recorded.map_err(|failure| {
            failure.context(format!(
                "record Version {version} of App {name} in the Registry"
            ))
        })?;
        // A deploy that lost its lease revokes nothing; the next Commit or a
        // cleanup does. Checked again once the cleanup is done, since its
        // reads and waits come between this check and the answer.
        let lost = |refused: Error| {
            refused.map_conflict(|why| format!(
                "App {name} now serves Version {version}, but the Commit's Stack lease was lost before it finished: {why}"
            ))
        };
        claimed().await.map_err(lost)?;
        let revoke_pending = self.revoke_superseded_tokens(name).await.is_err();
        claimed().await.map_err(lost)?;
        Ok(Committed {
            version,
            revoke_pending,
        })
    }

    /// The caller holds the App's Commit lock. A ready child is still private
    /// to this attempt until the Registry acknowledges the matching record.
    async fn commit_first_workerd(
        self: &Arc<Self>,
        name: &str,
        created: u64,
        commit: Deployed,
        claim: Option<&Claim>,
    ) -> Result<Committed, Error> {
        let fallback = self.live_entry(name, |entry| {
            self.refuse_while_closing()?;
            check_incarnation(name, created, entry.created)?;
            Ok(entry.record())
        })??;
        let claimed = || state::check_for(claim, name, fallback.managed_by.as_ref());
        claimed().await?;
        let artifacts = self.load_workers(name, &commit).await?;
        claimed().await?;
        let tracked = self.live_entry(name, |_| {
            self.refuse_while_closing()?;
            Ok(self.workerd_tasks.subscribe())
        })??;
        self.expose(name, &commit)?;
        let result = async {
            self.live_entry(name, |entry| entry.logs.set_scripts(deployed_scripts([&commit])))?;
            let candidate = self.start_workerd_candidate(&fallback, &commit, artifacts, candidate::CandidateClasses::Commit).await?;
            let node = Arc::new(self.own_workerd(candidate.instance, candidate.port, 0, tracked.clone()));
            let record = Record {
                port: candidate.port,
                version: Some(candidate.version.clone()),
                artifact: Some(commit.workers.last().expect("checked by worker_scripts").artifact.clone()),
                deployed: Some(commit),
                class_keys: candidate.class_keys,
                ..fallback.clone()
            };
            let recorded = async {
                claimed().await?;
                self.live_entry(name, |_| self.refuse_while_closing())??;
                if !node.running() {
                    return Err(Error::Conflict(format!("App {name}'s workerd candidate exited before Commit")));
                }
                self.write_record(&record, claim, fallback.clone()).await
            }.await;
            if let Err(error) = recorded {
                node.stop().await;
                return Err(error);
            }

            let installed = {
                let mut apps = self.apps.lock().unwrap();
                // DELETE marks the entry before waiting for this Commit lock.
                // It must see the acknowledged record even if we cannot publish.
                let entry = apps.get_mut(name).expect("Commit lock holds the App");
                entry.port = record.port;
                entry.version = record.version;
                entry.artifact = record.artifact;
                entry.deployed = record.deployed;
                entry.class_keys = record.class_keys;
                entry.exposing = None;
                entry.start_error = None;
                entry.logs.set_scripts(deployed_scripts(&entry.deployed));
                self.install_workerd(entry, &node)
            };
            self.changed.notify_one();
            if !installed {
                node.stop().await;
                self.supervise_workerd(name.to_owned(), created, None);
                return Err(Error::Conflict(format!(
                    "App {name} committed Version {}, but its Instance could not be published",
                    candidate.version
                )));
            }
            self.publish_services();
            self.supervise_workerd(name.to_owned(), created, Some(node));
            claimed().await.map_err(|refused| refused.map_conflict(|why| format!(
                "App {name} committed Version {}, but the Commit's Stack lease was lost before it finished: {why}",
                candidate.version
            )))?;
            Ok(Committed { version: candidate.version, revoke_pending: false })
        }.await;
        if result.is_err() {
            // A refused candidate no longer holds its Workers' log tags or
            // exposure; a post-CAS refusal keeps the acknowledged fields.
            if let Some(entry) = self.apps.lock().unwrap().get_mut(name) {
                entry.logs.set_scripts(deployed_scripts(&entry.deployed));
            }
            self.exposed(name);
        }
        result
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

    /// Issues the App a managed App token for a Deployment and adds the
    /// broker's URL and the token to `vars` as `secrets` names them. With a
    /// Stack lease, checked under the broker lock before and after the
    /// issue.
    async fn add_token(
        &self,
        name: &str,
        secrets: &CommitSecrets,
        vars: &mut BTreeMap<String, String>,
        claim: Option<&Claim>,
        managed_by: Option<&ManagedBy>,
    ) -> Result<(), Error> {
        let claimed = || state::check_for(claim, name, managed_by);
        let held = self.broker_lock(name).await?;
        self.live_entry(name, |_| ())?;
        // Checked under the broker lock, so no wait for it can outlast the
        // lease. The token record's write is never abandoned midway, since
        // it is unconditional and could land after a later issue's; it
        // runs to its end under the lock, and a lease lost meanwhile takes
        // the token back before the lock is let go.
        claimed().await?;
        let issued = self
            .secrets
            .issue(&held, name, true)
            .await
            .map_err(Error::Internal)?;
        if let Err(refused) = claimed().await {
            if let Err(error) = self.secrets.revoke(&held, name, &issued.id).await {
                log_line(
                    true,
                    &format!("[{name}]"),
                    &format!(
                        "organism: could not revoke the App token of a Commit that lost its Stack lease; the next Commit or cleanup does: {error:#}"
                    ),
                );
            }
            return Err(refused);
        }
        let url = issued.url.ok_or_else(|| {
            Error::Conflict("the secret broker has no URL to hand out".to_string())
        })?;
        vars.insert(secrets.url_var.clone(), url);
        vars.insert(secrets.token_var.clone(), issued.token);
        Ok(())
    }

    /// Runs `celld deploy` for each of `workers` with its Artifact, in
    /// order, each under the script [`worker_scripts`] names, and returns
    /// the last one's Version. Stops at the first that fails, with an error
    /// naming it.
    async fn deploy_all(
        &self,
        name: &str,
        commit: &Deployed,
        artifacts: &[Artifact],
        claim: Option<&Claim>,
    ) -> Result<String, Error> {
        let scripts = worker_scripts(name, commit)?;
        let mut version = String::new();
        for ((worker, artifact), script) in commit.workers.iter().zip(artifacts).zip(scripts) {
            version = (self.deploy_as(name, script, artifact, claim).await).map_err(|failure| {
                failure.context(format!(
                    "Commit Artifact {} of Worker {script} to App {name}",
                    worker.artifact
                ))
            })?;
        }
        Ok(version)
    }

    /// Records in the Registry that a Commit ending on `script` is under
    /// way, when the App's last Commit ended on another, so a restore whose
    /// daemon died before that Commit's last deploy finds the selector short
    /// of it ([`Record::committing`]). Nothing is written otherwise: a
    /// selector short of the last Commit's own script already shows it.
    async fn record_intent(&self, name: &str, script: &str, guarded: bool) -> Result<(), Error> {
        let record = self.live_entry(name, |entry| {
            let recorded = (entry.deployed.as_ref()).map(|deployed| served_script(name, deployed));
            (guarded || recorded != Some(script)).then(|| {
                entry.committing = Some(script.to_string());
                entry.access_commit_pending = guarded;
                entry.record()
            })
        })?;
        let Some(record) = record else {
            return Ok(());
        };
        let written = self.write_record(&record, None, record.clone()).await;
        written.map(|_| ()).map_err(|failure| {
            failure.context(format!(
                "record in the Registry that App {name}'s Commit is under way"
            ))
        })
    }

    /// Holds every Node start of the App until [`Self::release_starts`]:
    /// a crash restart, a restore's retry, and a Roll all wait. A Node that
    /// serves a Deployment never reads the selector again unless a forced
    /// reload asks it to (its polling is off, `CELLD_DEPLOY_POLL_S`); one
    /// that doesn't yet, still waiting for its first or starting, would read
    /// it at any moment, so it is stopped here and started again once the
    /// hold is let go. Runs under the App's Commit lock.
    async fn hold_starts(&self, name: &str) -> Result<(), Error> {
        let parked = self.live_entry(name, |entry| {
            entry.held.send_replace(true);
            let reading = (entry.node.as_ref())
                .is_some_and(|node| node.running() && node.announced_operator().is_none());
            let node = entry.node.take_if(|_| reading)?;
            node.retire();
            Some(node)
        })?;
        self.changed.notify_one();
        if let Some(node) = parked {
            log_line(
                false,
                &format!("[{name}/{}]", node.name),
                "organism: stopping the Node, which serves no Deployment yet, until the Commit deploys its last Worker",
            );
            node.stop(Shutdown::Preserve).await;
        }
        Ok(())
    }

    /// Lets go of the App's held Node starts once the Fleet's selector names
    /// the Worker it serves, its router or else its anchor, and
    /// starts its Node again if the hold stopped it. A Node that fails to
    /// start is retried with the crash backoff.
    pub(super) async fn release_starts(self: &Arc<Self>, name: &str) {
        let created = {
            let mut apps = self.apps.lock().unwrap();
            let Some(entry) = apps.get_mut(name) else {
                return;
            };
            let held = entry.held.send_replace(false);
            entry.committing = None;
            entry.access_commit_pending = false;
            entry.rolling_back = false;
            entry.rollback_error = None;
            entry.rollback_failures = 0;
            entry.rollback_log_reason = None;
            entry.rollback_generation += 1;
            let start = held && entry.node.is_none() && entry.deletion == Deletion::Live;
            start.then_some(entry.created)
        };
        self.changed.notify_one();
        let Some(created) = created else {
            return;
        };
        // Built before the `apps` lock is taken again, as every spawn path's.
        let base = self.node_base(name, created).await;
        let mut apps = self.apps.lock().unwrap();
        // Started, held again, or gone meanwhile.
        let waiting = apps.get(name).is_some_and(|entry| {
            entry.created == created
                && entry.deletion == Deletion::Live
                && entry.node.is_none()
                && held_starts(entry).is_none()
        });
        if !waiting || self.closing.load(Ordering::SeqCst) {
            return;
        }
        if let Err(error) = self.start_node(&mut apps, name, base) {
            let message = error.message();
            log_line(
                true,
                &format!("[{name}]"),
                &format!("organism: could not start the Node after the Commit: {message}"),
            );
            apps.get_mut(name).expect("tracked").start_error = Some(message);
            self.retry_start(name.to_string(), created);
        }
        drop(apps);
        self.changed.notify_one();
    }

    /// After a deploy of a Commit of several Workers failed: rolls the
    /// App back, or, should that fail as well, reports why, keeps its Node
    /// starts held, and retries with the cleanup backoff. Runs under the
    /// App's Commit lock.
    async fn recover(self: &Arc<Self>, name: &str) {
        let Err(error) = self.roll_back(name).await else {
            return;
        };
        self.rollback_failed(name, &error);
        let mut apps = self.apps.lock().unwrap();
        if apps.contains_key(name) {
            self.schedule_rollback(&mut apps, name, false);
        }
    }

    /// Records why rolling back failed, logging a changed root cause at
    /// once and a repeated one on power-of-two attempts.
    fn rollback_failed(&self, name: &str, error: &Error) {
        let message = error.message();
        let log = {
            let mut apps = self.apps.lock().unwrap();
            let Some(entry) = apps.get_mut(name) else {
                return;
            };
            entry.rollback_failures += 1;
            let reason = cleanup_log_reason(error);
            let changed = entry.rollback_log_reason.as_deref() != Some(reason.as_str());
            entry.rollback_log_reason = Some(reason);
            entry.rollback_error = Some(message.clone());
            changed || entry.rollback_failures.is_power_of_two()
        };
        if log {
            log_line(
                true,
                &format!("[{name}]"),
                &format!(
                    "organism: could not roll back to the last good Commit; Node starts stay held until it does: {message}"
                ),
            );
        }
        self.changed.notify_one();
    }

    /// Rolls the App back, at once and then with the cleanup backoff, if its
    /// Node starts are still held, as after a Commit whose task panicked.
    pub fn roll_back_if_held(self: &Arc<Self>, name: &str) {
        let mut apps = self.apps.lock().unwrap();
        if apps
            .get(name)
            .is_some_and(|entry| held_starts(entry).is_some())
        {
            self.schedule_rollback(&mut apps, name, true);
        }
    }

    /// Retries the rollback of the App `name` under its Commit lock with the
    /// cleanup backoff (`immediate` makes the first attempt at once) until
    /// it succeeds, the hold is let go by other means (a Commit that deploys
    /// its last Worker), or the App is gone. Supersedes any retry
    /// scheduled before. Called with the `apps` lock held.
    pub(super) fn schedule_rollback(
        self: &Arc<Self>,
        apps: &mut BTreeMap<String, Entry>,
        name: &str,
        immediate: bool,
    ) {
        let entry = apps.get_mut(name).expect("tracked");
        entry.rollback_generation += 1;
        let (created, generation) = (entry.created, entry.rollback_generation);
        let supervisor = Arc::downgrade(self);
        let name = name.to_string();
        tokio::spawn(async move {
            let mut backoff = Backoff::default();
            let mut wait = !immediate;
            loop {
                if std::mem::replace(&mut wait, true) {
                    tokio::time::sleep(backoff.delay(None, Duration::ZERO)).await;
                }
                let Some(supervisor) = supervisor.upgrade() else {
                    return;
                };
                let current = |entry: &mut Entry| {
                    (entry.created == created
                        && entry.rollback_generation == generation
                        && held_starts(entry).is_some())
                    .then(|| entry.commit.clone())
                };
                if supervisor.registry.fence().is_cancelled()
                    || supervisor.refuse_while_closing().is_err()
                {
                    return;
                }
                let Ok(Some(lock)) = supervisor.live_entry(&name, current) else {
                    return;
                };
                let _committing = lock.lock().await;
                if !matches!(supervisor.live_entry(&name, current), Ok(Some(_))) {
                    return;
                }
                match supervisor.roll_back(&name).await {
                    Ok(()) => return,
                    Err(error) => supervisor.rollback_failed(&name, &error),
                }
            }
        });
    }

    /// Deploys the App's last good Commit again, every Worker's Artifact as
    /// that Commit deployed it, so the selector names its router or anchor and
    /// each other member's named pointer its Artifact once more, then
    /// lets go of the App's held Node starts and reloads its Nodes. A fresh
    /// App token stands in for the one that Commit carried. Without a record
    /// of that Commit, nothing is deployed, which is only enough when the
    /// selector names no member the App doesn't serve. Runs under the App's
    /// Commit lock.
    async fn roll_back(self: &Arc<Self>, name: &str) -> Result<(), Error> {
        let (deployed, pending) = self.live_entry(name, |entry| {
            (entry.deployed.clone(), entry.access_commit_pending)
        })?;
        let Some(deployed) = deployed else {
            let selector = (self.read_selector(name).await).map_err(Error::Internal)?;
            if selector.is_some_and(|selector| pending || !selector.names_served(name)) {
                return Err(Error::Conflict(format!(
                    "App {name} has no recorded Commit to roll back to; its next Commit deploys the Worker it serves"
                )));
            }
            self.release_starts(name).await;
            let record = self.live_entry(name, |entry| entry.record())?;
            if let Err(error) = self.write_record(&record, None, record.clone()).await {
                log_line(
                    true,
                    &format!("[{name}]"),
                    &format!(
                        "organism: could not record that App {name}'s Commit ended: {}",
                        error.message()
                    ),
                );
            }
            return Ok(());
        };
        let version = async {
            let artifacts = self.load_workers(name, &deployed).await?;
            let mut vars = deployed.vars.clone();
            if let Some(secrets) = &deployed.secrets {
                self.add_token(name, secrets, &mut vars, None, None).await?;
            }
            let artifacts = with_vars(artifacts, &vars)?;
            self.deploy_all(name, &deployed, &artifacts, None).await
        }
        .await
        .map_err(|failure| {
            failure.context(format!("roll App {name} back to its last good Commit"))
        })?;
        let record = self.live_entry(name, |entry| {
            entry.version = Some(version.clone());
            let mut record = entry.record();
            record.access_commit_pending = false;
            record.committing = None;
            record.rolling_back = false;
            record
        })?;
        let guarded = pending || gated_access(&deployed);
        if guarded {
            self.write_record(&record, None, record.clone()).await?;
        }
        self.release_starts(name).await;
        log_line(
            false,
            &format!("[{name}]"),
            &format!("organism: rolled back to the last good Commit, Version {version}"),
        );
        if !guarded && let Err(error) = self.write_record(&record, None, record.clone()).await {
            log_line(
                true,
                &format!("[{name}]"),
                &format!(
                    "organism: could not record rolled-back Version {version} in the Registry: {}",
                    error.message()
                ),
            );
        }
        if let Err(error) = self.converge(name, &version).await {
            log_line(
                true,
                &format!("[{name}]"),
                &format!("organism: {}", error.message()),
            );
        }
        Ok(())
    }

    /// Revokes the App tokens Commits issued for Deployments the App no
    /// longer serves, and returns how many it revoked. Runs under the App's
    /// Commit lock.
    /// A deploy token's `scope` must reach the App, checked against the
    /// incarnation the cleanup then holds the Commit lock of, which a
    /// delete waits for.
    pub async fn clean_up_tokens(&self, name: &str, scope: Option<&Scope>) -> Result<usize, Error> {
        let (lock, created) = self.live_entry(name, |entry| {
            access::reach_app(scope, name, entry.managed_by.as_ref())
                .map(|()| (entry.commit.clone(), entry.created))
        })??;
        let _committing = lock.lock().await;
        // The selector may name a member the App doesn't serve, which
        // converging on it would have every Node serve.
        let held = self.live_entry(name, |entry| {
            check_incarnation(name, created, entry.created).map(|()| held_starts(entry).is_some())
        })??;
        if held {
            return Err(Error::Conflict(format!(
                "App {name}'s last Commit is not rolled back yet; clean up its App tokens once it is"
            )));
        }
        // Refused the same way every other broker route is.
        self.require_broker()?;
        self.revoke_superseded_tokens(name).await
    }

    /// Revokes every Commit-issued token of the App except those the
    /// Deployment celld serves carries. Which Deployment that is comes from
    /// celld's own pointer in the Prefix, never from organismd's records, so
    /// an interrupted Commit can't make a live token look superseded; every
    /// Node must serve it first, so none still runs an older one. Anything
    /// unknown (a pointer or manifest that can't be read) revokes nothing.
    /// Callers hold the App's Commit lock.
    async fn revoke_superseded_tokens(&self, name: &str) -> Result<usize, Error> {
        if !self.secrets.configured() {
            return Ok(0);
        }
        let served = self
            .served_deployment(name)
            .await
            .map_err(|error| self.revocation_failed(name, error))?;
        let keep = match served {
            None => Vec::new(),
            Some(served) => {
                self.converge(name, &served.version).await?;
                served.tokens
            }
        };
        let held = self.secrets.lock(name).await;
        self.live_entry(name, |_| ())?;
        self.secrets
            .revoke_managed_but(&held, name, &keep)
            .await
            .map_err(|error| self.revocation_failed(name, error))
    }

    fn revocation_failed(&self, name: &str, error: anyhow::Error) -> Error {
        log_line(
            true,
            &format!("[{name}]"),
            &format!("organism: could not revoke superseded App tokens: {error:#}"),
        );
        Error::Internal(error)
    }

    /// The Fleet's selector, celld's `deploy/current.json` in the App's
    /// Prefix; `None` before any deploy.
    async fn read_selector(&self, name: &str) -> anyhow::Result<Option<Selector>> {
        let Some(pointer) = (self.celld.credentials())
            .prefix_bucket(name, &self.bucket)?
            .get(&format!("{name}/deploy/current.json"))
            .await?
        else {
            return Ok(None);
        };
        let pointer: Value = serde_json::from_slice(&pointer)
            .with_context(|| format!("read App {name}'s deploy pointer"))?;
        let (Some(version), Some(prefix)) =
            (pointer["version"].as_str(), pointer["prefix"].as_str())
        else {
            anyhow::bail!("App {name}'s deploy pointer names no Version and prefix");
        };
        Ok(Some(Selector {
            version: version.to_string(),
            prefix: prefix.to_string(),
            script: pointer["script_name"].as_str().map(str::to_string),
        }))
    }

    /// The Deployment celld serves for the App, from `deploy/current.json`
    /// in its Prefix, with the ids of the App tokens its manifest carries;
    /// `None` when it serves none yet.
    async fn served_deployment(&self, name: &str) -> anyhow::Result<Option<Served>> {
        let Some(Selector {
            version, prefix, ..
        }) = self.read_selector(name).await?
        else {
            return Ok(None);
        };
        let manifest = (self.celld.credentials())
            .prefix_bucket(name, &self.bucket)?
            .get(&format!("{name}/{prefix}/manifest.json"))
            .await?
            .with_context(|| format!("App {name}'s served Deployment has no manifest"))?;
        let manifest: Value = serde_json::from_slice(&manifest)
            .with_context(|| format!("read App {name}'s served manifest"))?;
        let mut tokens = Vec::new();
        collect_tokens(&manifest, &mut tokens);
        Ok(Some(Served { version, tokens }))
    }

    /// Sets `record`'s Version to the one celld serves, rewriting the record
    /// when they differ. A pointer that can't be read leaves it as it was.
    /// Returns whether the selector names another script than the one the
    /// App's last Commit ended on, or the one a Commit under way would have
    /// ([`Record::committing`]), as a member other than the anchor, or a
    /// routed App's anchor, left by a Commit cut short between its first and
    /// last deploy, which is rolled back rather than adopted. Without a record
    /// of either, only a member other than the anchor is.
    pub(super) async fn adopt_served_version(&self, record: &mut Record) -> bool {
        let name = record.app.name.clone();
        let gated = record
            .deployed
            .as_ref()
            .filter(|commit| gated_access(commit));
        if record.access_commit_pending || record.rolling_back {
            return true;
        }
        let selector = match self.read_selector(&name).await {
            Ok(selector) => selector,
            Err(error) => {
                eprintln!("organismd: could not read the Deployment App {name} serves: {error:#}");
                return gated.is_some();
            }
        };
        let ends_on = (record.committing.as_deref())
            .or_else(|| (record.deployed.as_ref()).map(|deployed| served_script(&name, deployed)));
        let cut_short = |selector: &Selector| match (ends_on, selector.script.as_deref()) {
            (Some(ends_on), Some(script)) => script != ends_on,
            _ => !selector.names_served(&name),
        };
        // A rollback after failed migrations, unfinished: the Fleet may
        // serve the failed Commit (ADR 0020).
        if selector.as_ref().is_some_and(cut_short) {
            return true;
        }
        if let Some(commit) = gated {
            if !selector.as_ref().is_some_and(|selector| {
                selector.script.as_deref() == Some(ROUTER_SCRIPT)
                    && Some(selector.version.as_str()) == record.version.as_deref()
            }) {
                return true;
            }
            if let Err(error) = self.load_workers(&name, commit).await {
                eprintln!(
                    "organismd: cannot restore gated App {name}: {}",
                    error.message()
                );
                return true;
            }
            return false;
        }
        let served = selector.map(|selector| selector.version);
        if served.is_none() || served == record.version {
            return false;
        }
        eprintln!(
            "organismd: App {name} serves Version {}, not its recorded {}; adopting it",
            served.as_deref().unwrap_or("-"),
            record.version.as_deref().unwrap_or("-"),
        );
        record.version = served;
        record.artifact = None;
        record.deployed = None;
        match self.registry.put(record, record.stored.clone()).await {
            Ok(stored) => record.stored = Some(stored),
            Err(error) => {
                record.stored = None;
                eprintln!("organismd: could not record App {name}'s served Version: {error:#}");
            }
        }
        false
    }

    /// Materializes the Artifact as the script `script` of the App `name`'s
    /// Fleet into a project directory of its own, runs `celld deploy` on it,
    /// and removes it again. celld deploy starts only while the Commit's
    /// Stack lease, if it presented one, is live, and then runs to its end
    /// whatever becomes of that lease: celld publishes Queue consumer
    /// attachments before it moves either Deployment pointer, and a deploy
    /// stopped in between would leave attachments no later deploy cleans up.
    /// Only losing the Bucket lease kills it.
    async fn deploy_as(
        &self,
        name: &str,
        script: &str,
        artifact: &Artifact,
        claim: Option<&Claim>,
    ) -> Result<String, Error> {
        let commits = self.app_dir(name).join("commits");
        let project = async {
            std::fs::create_dir_all(&commits)
                .with_context(|| format!("create {}", commits.display()))?;
            // Removed on drop too, should this future be dropped midway.
            tempfile::TempDir::new_in(&commits)
                .with_context(|| format!("create a project directory in {}", commits.display()))
        };
        let project = project.await.map_err(Error::Internal)?;
        let deployed = async {
            (artifact.materialize(script, project.path())).map_err(Error::Internal)?;
            (self.write_assets(artifact, project.path()).await).map_err(Error::Internal)?;
            state::check(claim).await?;
            let bucket = self.fleet_bucket(name);
            let created = self.live_entry(name, |entry| entry.created)?;
            let credentials =
                (self.celld.credentials().ensure(name, created).await).map_err(Error::Internal)?;
            let run = self.celld.deploy(project.path(), &bucket, &credentials);
            (lease::guard(self.bucket.fence(), run).await).map_err(Error::Internal)
        }
        .await;
        let path = project.path().to_path_buf();
        if let Err(error) = project.close() {
            log_line(
                true,
                &format!("[{name}]"),
                &format!("organism: could not remove {}: {error}", path.display()),
            );
        }
        deployed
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

    /// Applies the migrations of `databases` with `celld d1 migrations
    /// apply`, one database after another, through the App's Nodes. celld
    /// skips what a database's tracking table records, so a repeat applies
    /// nothing. Stops at the first failure, with an error naming the
    /// database and, when celld's output does, the file.
    async fn migrate(
        &self,
        name: &str,
        databases: &[artifact::d1::Database],
    ) -> Result<(), String> {
        if databases.is_empty() {
            return Ok(());
        }
        let commits = self.app_dir(name).join("commits");
        let bucket = self.fleet_bucket(name);
        let created =
            (self.live_entry(name, |entry| entry.created)).map_err(|error| error.message())?;
        for database in databases {
            let db = &database.name;
            let failed =
                |why: &str| format!("D1 migrations of database {db} failed for App {name}: {why}");
            let project = std::fs::create_dir_all(&commits)
                .with_context(|| format!("create {}", commits.display()))
                .and_then(|()| {
                    tempfile::TempDir::new_in(&commits).with_context(|| {
                        format!("create a project directory in {}", commits.display())
                    })
                })
                .and_then(|project| database.materialize(project.path()).map(|()| project));
            let project = project.map_err(|error| failed(&format!("{error:#}")))?;
            let files: Vec<&str> = (database.files.iter())
                .map(|(file, _)| file.as_str())
                .collect();
            let applied = async {
                let credentials = self.celld.credentials().ensure(name, created).await?;
                let run = self
                    .celld
                    .migrate_d1(project.path(), db, &files, &bucket, &credentials);
                lease::guard(self.bucket.fence(), async { Ok(run.await) }).await
            }
            .await;
            let path = project.path().to_path_buf();
            if let Err(error) = project.close() {
                log_line(
                    true,
                    &format!("[{name}]"),
                    &format!("organism: could not remove {}: {error}", path.display()),
                );
            }
            let log_applied = |applied: &[String]| {
                for file in applied {
                    log_line(
                        false,
                        &format!("[{name}]"),
                        &format!("organism: applied D1 migration {file} to database {db}"),
                    );
                }
            };
            match applied {
                Ok(Ok(applied)) => log_applied(&applied),
                // The files applied before the failure stay applied.
                Ok(Err(failure)) => {
                    log_applied(&failure.applied);
                    return Err(match failure.file {
                        Some(file) => format!(
                            "D1 migration {file} of database {db} failed for App {name}: {}",
                            failure.error
                        ),
                        None => failed(&failure.error),
                    });
                }
                Err(error) => return Err(failed(&format!("{error:#}"))),
            }
        }
        Ok(())
    }

    /// Sets or clears the App's `migrationError` and records it in the
    /// Registry, logging a write that fails. Runs under the App's Commit
    /// lock.
    async fn record_migration_error(&self, name: &str, error: Option<String>) {
        let record = self.live_entry(name, |entry| {
            (entry.migration_error != error).then(|| {
                entry.migration_error = error.clone();
                entry.record()
            })
        });
        let Ok(Some(record)) = record else {
            return;
        };
        self.changed.notify_one();
        if let Err(failure) = self.write_record(&record, None, record.clone()).await {
            log_line(
                true,
                &format!("[{name}]"),
                &format!(
                    "organism: could not record App {name}'s migration error in the Registry: {}",
                    failure.message()
                ),
            );
        }
    }

    /// After a Commit's migrations failed: rolls the App back to its
    /// previous Commit, `previous`, through the rollback a cut-short Commit
    /// takes, or, on a first Commit, which has none, keeps `version` and
    /// records `failure` as the App's `migrationError` until a Commit's
    /// migrations succeed. The rollback is recorded in the Registry
    /// (`Record::rolling_back`) before it starts, so a restore that finds
    /// it unfinished rolls back again rather than adopt the failed Commit.
    /// Returns the Commit's error. Runs under the App's Commit lock.
    async fn migration_failed(
        self: &Arc<Self>,
        name: &str,
        version: &str,
        failure: String,
        previous: Previous,
    ) -> Error {
        log_line(true, &format!("[{name}]"), &format!("organism: {failure}"));
        if previous.deployed.is_none() {
            self.record_migration_error(name, Some(failure.clone()))
                .await;
            return Error::Internal(anyhow!(
                "{failure}; App {name} keeps Version {version}, since it has no earlier Commit to roll back to"
            ));
        }
        // The previous Commit keeps its own migration error, should its
        // migrations have failed too.
        let failed_before = previous.migration_error.is_some();
        let restored = self.live_entry(name, |entry| {
            entry.version = previous.version;
            entry.artifact = previous.artifact;
            entry.access_commit_pending |= entry.deployed.as_ref().is_some_and(gated_access)
                || previous.deployed.as_ref().is_some_and(gated_access);
            entry.deployed = previous.deployed;
            entry.app = previous.app;
            entry.migration_error = previous.migration_error;
            entry.rolling_back = true;
            entry.logs.set_scripts(deployed_scripts(&entry.deployed));
            entry.record()
        });
        let Ok(record) = restored else {
            return Error::Internal(anyhow!("{failure}; App {name} is gone"));
        };
        self.publish_services();
        self.changed.notify_one();
        if let Err(error) = self.write_record(&record, None, record.clone()).await {
            log_line(
                true,
                &format!("[{name}]"),
                &format!(
                    "organism: could not record in the Registry that App {name} rolls back: {}",
                    error.message()
                ),
            );
        }
        if let Err(error) = self.hold_starts(name).await {
            return Error::Internal(anyhow!("{failure}; {}", error.message()));
        }
        self.recover(name).await;
        let target = match failed_before {
            false => "the last good Commit",
            true => "the previous Commit, whose own migrations failed too",
        };
        let rollback = self.live_entry(name, |entry| entry.rollback_error.clone());
        match rollback.ok().flatten() {
            None => Error::Internal(anyhow!("{failure}; rolled back to {target}")),
            Some(error) => Error::Internal(anyhow!(
                "{failure}; rolling back to {target} failed, and is retried: {error}"
            )),
        }
    }

    /// Reloads the App's Nodes until each reports `version` and is healthy.
    /// The Node set is read afresh each round, so a Node moved to a new port
    /// meanwhile is reloaded too.
    async fn converge(&self, name: &str, version: &str) -> Result<(), Error> {
        let deadline = Instant::now() + CONVERGE_TIMEOUT;
        let mut adopted = HashSet::new();
        loop {
            let nodes = self.live_entry(name, |entry| entry.node.clone())?;
            let checks = nodes.iter().map(|node| {
                let adopted = adopted.contains(&node.pid);
                async move {
                    if !node.running() {
                        return Err(format!("Node {} has exited", node.name));
                    }
                    if !adopted {
                        match node.reload().await {
                            Ok(served) if served == version => {}
                            Ok(served) => {
                                return Err(format!("Node {} serves Version {served}", node.name));
                            }
                            Err(error) => return Err(format!("Node {}: {error:#}", node.name)),
                        }
                    }
                    // Adopted from here on, even if not yet healthy.
                    let healthy = node.check_health().await;
                    Ok::<_, String>((node.pid, healthy, node.name.clone()))
                }
            });
            let mut pending = Vec::new();
            for result in futures::future::join_all(checks).await {
                match result {
                    Ok((pid, healthy, node)) => {
                        adopted.insert(pid);
                        if !healthy {
                            pending.push(format!(
                                "Node {node} serves Version {version} but is not healthy"
                            ));
                        }
                    }
                    Err(reason) => pending.push(reason),
                }
            }
            if pending.is_empty() {
                return Ok(());
            }
            if Instant::now() >= deadline {
                return Err(Error::Internal(anyhow!(
                    "App {name} deployed Version {version}, but not every Node serves it after {}s: {}",
                    CONVERGE_TIMEOUT.as_secs(),
                    pending.join("; ")
                )));
            }
            tokio::time::sleep(CONVERGE_POLL).await;
        }
    }
}
