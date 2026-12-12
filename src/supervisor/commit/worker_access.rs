//! Commit contract for tailnet Worker Access.

use std::collections::BTreeMap;

use crate::token::sha256_hex;
use serde::{Deserialize, Serialize};

use super::{Deployed, Error};
use crate::artifact::Artifact;
use crate::workerd::config::RouterPlan;

pub(crate) const VERSION: u32 = 1;
const ACCESS_VAR: &str = "__ORGANISM_ACCESS";

/// The version and summary of a Worker's policy, plus its compiled IR for workerd.
#[derive(Clone, Debug, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct WorkerAccess {
    pub version: u32,
    pub digest: String,
    pub policy_count: usize,
    pub requires_caps: bool,
    /// The exact compiled JSON bytes covered by `digest` (absent in celld records).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub policy: Option<String>,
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

fn invalid(reason: &str) -> Error {
    Error::Invalid(format!("Worker Access: {reason}"))
}

pub(crate) fn gated(commit: &Deployed) -> bool {
    commit.workers.iter().any(|worker| worker.access.is_some())
}

pub(super) fn router_plan<'a>(
    name: &'a str,
    commit: &'a Deployed,
    max_request_body_bytes: u64,
) -> Result<RouterPlan<'a>, Error> {
    let scripts = super::workerd_worker_scripts(name, commit)?;
    let mut plan = RouterPlan {
        app: name,
        default_script: commit.default_script.as_deref().unwrap_or(name),
        services: BTreeMap::new(),
        hostnames: BTreeMap::new(),
        policies: BTreeMap::new(),
        max_request_body_bytes,
    };
    for (script, worker) in scripts.into_iter().zip(&commit.workers) {
        if worker.service.is_some() {
            plan.services.insert(script, script);
        }
        if let Some(public) = &worker.public {
            for host in &public.hostnames {
                if plan.hostnames.insert(host.as_str(), script).is_some() {
                    return Err(Error::Invalid(format!(
                        "public.hostname: {host} names two Workers"
                    )));
                }
            }
        }
        let raw = worker
            .access
            .as_ref()
            .map(|marker| {
                let raw = marker
                    .policy
                    .as_deref()
                    .ok_or_else(|| invalid("missing compiled policy IR"))?;
                validate_policy(marker, raw)?;
                Ok(raw)
            })
            .transpose()?;
        plan.policies.insert(script, raw);
    }
    Ok(plan)
}

fn validate_policy(marker: &WorkerAccess, raw: &str) -> Result<(), Error> {
    let policy: Access = serde_json::from_str(raw).map_err(|_| invalid("malformed policy IR"))?;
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
    Ok(())
}

/// A legacy policy table is not native Access metadata. Refuse it rather
/// than silently treating a Commit without native markers as ungated.
pub(super) fn reject_legacy_policy_vars(
    commit: &Deployed,
    artifacts: &[Artifact],
) -> Result<(), Error> {
    if commit.vars.contains_key(ACCESS_VAR)
        || artifacts.iter().any(|artifact| {
            artifact
                .config
                .get("vars")
                .and_then(|vars| vars.get(ACCESS_VAR))
                .is_some()
        })
    {
        return Err(invalid(
            "legacy policy vars are not supported; use workers[].access.policy",
        ));
    }
    Ok(())
}
