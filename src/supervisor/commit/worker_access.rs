//! The immutable Commit/Artifact contract for a tailnet Worker Access gate.

use std::collections::BTreeMap;

use crate::token::sha256_hex;
use serde::{Deserialize, Serialize};

use super::{Deployed, Error, ROUTER_SCRIPT};
use crate::artifact::Artifact;

pub(crate) const VERSION: u32 = 1;
const ACCESS_VAR: &str = "__ORGANISM_ACCESS";
const ROUTES_VAR: &str = "__ORGANISM_ROUTES";

/// The version and summary of the policy in the staged router Artifact.
#[derive(Clone, Debug, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct WorkerAccess {
    pub version: u32,
    pub digest: String,
    pub policy_count: usize,
    pub requires_caps: bool,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Access {
    version: u32,
    policies: Vec<Clause>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Clause {
    include: Vec<Predicate>,
    require: Vec<Predicate>,
    exclude: Vec<Predicate>,
}

#[derive(Deserialize)]
#[serde(tag = "kind", rename_all = "camelCase", deny_unknown_fields)]
enum Predicate {
    Everyone,
    Email { value: String },
    EmailDomain { value: String },
    CapGroup { value: String },
    CapService { value: String },
    Group { clause: Clause },
}

fn domain(value: &str) -> bool {
    !value.is_empty() && value.len() <= 253 && value.split('.').all(slug)
}

fn slug(value: &str) -> bool {
    crate::app::validate_name(value).is_ok()
}

fn email(value: &str) -> bool {
    let Some((local, host)) = value.split_once('@') else {
        return false;
    };
    value.len() <= 254
        && !local.starts_with("=?")
        && local.len() <= 64
        && domain(host)
        && local.split('.').all(|part| {
            !part.is_empty()
                && part
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b"!#$%&'*+/=?^_`{|}~-".contains(&b))
        })
}

impl Clause {
    fn requirements(&self) -> Option<bool> {
        if self.include.is_empty() {
            return None;
        }
        let mut caps = false;
        for item in self
            .include
            .iter()
            .chain(&self.require)
            .chain(&self.exclude)
        {
            caps |= match item {
                Predicate::Everyone => true,
                Predicate::Email { value } if email(value) => false,
                Predicate::EmailDomain { value } if domain(value) => false,
                Predicate::CapGroup { value } | Predicate::CapService { value } if slug(value) => {
                    true
                }
                Predicate::Group { clause } => clause.requirements()?,
                _ => return None,
            };
        }
        Some(caps)
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Table {
    version: u32,
    app: String,
    bindings: BTreeMap<String, Binding>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Binding {
    script: String,
    // The exact serialized IR whose digest the Commit carries. JSON null
    // explicitly identifies an ungated Worker (a missing key isn't a policy).
    policy: serde_json::Value,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct Routes {
    default_script: String,
    services: BTreeMap<String, String>,
    #[serde(default)]
    hostnames: BTreeMap<String, String>,
    #[serde(default, rename = "crons")]
    _crons: BTreeMap<String, Vec<String>>,
    #[serde(default, rename = "scheduled")]
    _scheduled: BTreeMap<String, String>,
}

fn invalid(reason: &str) -> Error {
    Error::Invalid(format!("Worker Access: {reason}"))
}

pub(crate) fn gated(commit: &Deployed) -> bool {
    commit.workers.iter().any(|worker| worker.access.is_some())
}

/// The table is reserved even for ungated Commits, so a client cannot
/// accidentally omit the markers or replace the table with Commit vars.
pub(super) fn check(name: &str, commit: &Deployed, artifacts: &[Artifact]) -> Result<(), Error> {
    if commit.vars.contains_key(ACCESS_VAR)
        || commit
            .secrets
            .as_ref()
            .is_some_and(|secrets| secrets.url_var == ACCESS_VAR || secrets.token_var == ACCESS_VAR)
    {
        return Err(invalid(
            "the policy var is reserved for the router Artifact",
        ));
    }
    for (worker, artifact) in commit.workers.iter().zip(artifacts) {
        if (!worker.router || !gated(commit))
            && artifact
                .config
                .get("vars")
                .and_then(|vars| vars.get(ACCESS_VAR))
                .is_some()
        {
            return Err(invalid(
                "a policy table needs a gated Commit and its router",
            ));
        }
    }
    if !gated(commit) {
        return Ok(());
    }
    let (Some(default), Some(router)) = (commit.default_script.as_ref(), artifacts.last()) else {
        return Err(invalid("a gated Commit needs a router and defaultScript"));
    };
    if !commit.workers.last().is_some_and(|worker| worker.router)
        || router.module.is_none()
        || !router.assets.is_empty()
        || router.config.contains_key("assets")
    {
        return Err(invalid(
            "a gated Commit must serve a router with code and no assets",
        ));
    }
    let vars = router
        .config
        .get("vars")
        .ok_or_else(|| invalid("missing router vars"))?;
    let read = |key: &str| {
        vars[key]
            .as_str()
            .ok_or_else(|| invalid("missing router table"))
    };
    let table: Table = serde_json::from_str(read(ACCESS_VAR)?)
        .map_err(|_| invalid("malformed router policy table"))?;
    if table.version != VERSION
        || table.app != name
        || table.bindings.len() + 1 != commit.workers.len()
    {
        return Err(invalid(
            "the router policy table does not match the App's Commit",
        ));
    }
    let routes: Routes = serde_json::from_str(read(ROUTES_VAR)?)
        .map_err(|_| invalid("malformed router route table"))?;
    let mut bindings = BTreeMap::new();
    for service in router
        .config
        .get("services")
        .and_then(|value| value.as_array())
        .into_iter()
        .flatten()
    {
        let Some(binding) = service["binding"].as_str() else {
            return Err(invalid("invalid router binding"));
        };
        if bindings.insert(binding, service).is_some() {
            return Err(invalid("duplicate router binding"));
        }
    }
    let mut scripts = BTreeMap::new();
    for (binding, entry) in &table.bindings {
        let valid_binding = bindings.get(binding.as_str()).is_some_and(|service| {
            service["service"].as_str() == Some(&entry.script)
                && service.get("entrypoint").is_none()
        });
        if !valid_binding
            || entry.script == ROUTER_SCRIPT
            || scripts.insert(entry.script.as_str(), binding).is_some()
        {
            return Err(invalid(
                "the router policy table does not match its service bindings",
            ));
        }
    }
    let mut services = BTreeMap::new();
    let mut hostnames = BTreeMap::new();
    for worker in commit.workers.iter().filter(|worker| !worker.router) {
        let script = worker.script.as_deref().expect("checked by worker_scripts");
        let binding = scripts
            .get(script)
            .ok_or_else(|| invalid("missing Worker in router policy table"))?;
        let entry = &table.bindings[*binding];
        if worker.service.is_some() {
            services.insert(script.to_string(), (*binding).clone());
        }
        if let Some(public) = &worker.public {
            for host in &public.hostnames {
                hostnames.insert(host.clone(), (*binding).clone());
            }
        }
        let Some(marker) = &worker.access else {
            if !entry.policy.is_null() {
                return Err(invalid("unmarked router policy"));
            }
            continue;
        };
        let raw = entry
            .policy
            .as_str()
            .ok_or_else(|| invalid("missing marked router policy"))?;
        let policy: Access =
            serde_json::from_str(raw).map_err(|_| invalid("malformed policy IR"))?;
        let mut requires_caps = false;
        for clause in &policy.policies {
            requires_caps |= clause
                .requirements()
                .ok_or_else(|| invalid("invalid policy clause"))?;
        }
        if policy.version != VERSION
            || marker.version != VERSION
            || policy.policies.is_empty()
            || marker.policy_count != policy.policies.len()
            || marker.requires_caps != requires_caps
            || marker.digest != sha256_hex(raw.as_bytes())
        {
            return Err(invalid("the policy IR does not match the Worker's marker"));
        }
    }
    if scripts.get(default.as_str()).copied() != Some(&routes.default_script)
        || services != routes.services
        || hostnames != routes.hostnames
    {
        return Err(invalid("the router route table does not match the Commit"));
    }
    Ok(())
}
