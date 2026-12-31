//! Commit contract for tailnet Worker Access.

use std::{collections::BTreeMap, fmt, marker::PhantomData, sync::Arc};

use crate::token::sha256_hex;
use serde::de::{MapAccess, Visitor, value::MapAccessDeserializer};
use serde::{Deserialize, Deserializer, Serialize};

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
    /// The exact compiled JSON bytes covered by `digest` (absent in legacy records).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub policy: Option<String>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Access {
    version: u32,
    policies: Vec<Object<Clause>>,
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
    Group { clause: Object<Clause> },
}

/// Derived structs also accept positional sequences. The router requires
/// objects, so forward only map input without collecting or losing duplicate keys.
struct Object<T>(T);

impl<'de, T: Deserialize<'de>> Deserialize<'de> for Object<T> {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct ObjectVisitor<T>(PhantomData<T>);

        impl<'de, T: Deserialize<'de>> Visitor<'de> for ObjectVisitor<T> {
            type Value = Object<T>;

            fn expecting(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
                formatter.write_str("a JSON object")
            }

            fn visit_map<M: MapAccess<'de>>(self, map: M) -> Result<Self::Value, M::Error> {
                T::deserialize(MapAccessDeserializer::new(map)).map(Object)
            }
        }

        deserializer.deserialize_map(ObjectVisitor(PhantomData))
    }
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
                Predicate::Group {
                    clause: Object(clause),
                } => clause.requirements()?,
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
        addresses: Vec::new(),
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
    let Object(policy) =
        serde_json::from_str::<Object<Access>>(raw).map_err(|_| invalid("malformed policy IR"))?;
    let mut requires_caps = false;
    for Object(clause) in &policy.policies {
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
    artifacts: &[Arc<Artifact>],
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

#[cfg(test)]
mod tests {
    use super::*;

    const EMAIL: &str = r#"{"kind":"email","value":"test@example.org"}"#;

    fn clause(predicate: &str) -> String {
        format!(r#"{{"include":[{predicate}],"require":[],"exclude":[]}}"#)
    }

    fn policy(clause: &str) -> String {
        format!(r#"{{"version":1,"policies":[{clause}]}}"#)
    }

    fn marker(raw: &str) -> WorkerAccess {
        WorkerAccess {
            version: VERSION,
            digest: sha256_hex(raw.as_bytes()),
            policy_count: 1,
            requires_caps: false,
            policy: None,
        }
    }

    #[test]
    fn policy_requires_objects_at_root_and_at_every_clause() {
        let group = |clause: &str| format!(r#"{{"kind":"group","clause":{clause}}}"#);
        let array_clause = format!("[[{EMAIL}],[],[]]");
        for raw in [
            format!("[1,[{}]]", clause(EMAIL)),
            policy(&array_clause),
            policy(&clause(&group(&array_clause))),
            "null".to_owned(),
            policy("false"),
            policy(&clause(&group(r#""not an object""#))),
        ] {
            assert!(
                matches!(validate_policy(&marker(&raw), &raw), Err(Error::Invalid(message))
                    if message == "Worker Access: malformed policy IR"),
                "{raw}"
            );
        }
    }

    #[test]
    fn policy_accepts_objects_and_checks_the_original_bytes() {
        let nested = clause(&format!(r#"{{"kind":"group","clause":{}}}"#, clause(EMAIL)));
        let raw = policy(&nested);
        let padded = format!(" \n{raw}\n");
        assert!(validate_policy(&marker(&raw), &raw).is_ok());
        assert!(validate_policy(&marker(&padded), &padded).is_ok());
        assert!(matches!(
            validate_policy(&marker(&raw), &padded),
            Err(Error::Invalid(message)) if message.contains("does not match")
        ));
    }

    #[test]
    fn policy_rejects_duplicate_and_unknown_object_fields() {
        let valid = policy(&clause(EMAIL));
        let group = clause(&format!(r#"{{"kind":"group","clause":{}}}"#, clause(EMAIL)));
        for raw in [
            valid.replace(r#""version":1"#, r#""version":1,"version":1"#),
            valid.replace(r#""version":1"#, r#""version":1,"extra":null"#),
            valid.replace(r#""exclude":[]"#, r#""exclude":[],"exclude":[]"#),
            valid.replace(r#""exclude":[]"#, r#""exclude":[],"extra":null"#),
            policy(&group.replacen(r#""exclude":[]"#, r#""exclude":[],"exclude":[]"#, 1)),
            policy(&group.replacen(r#""exclude":[]"#, r#""exclude":[],"extra":null"#, 1)),
        ] {
            assert!(
                matches!(validate_policy(&marker(&raw), &raw), Err(Error::Invalid(message))
                    if message == "Worker Access: malformed policy IR"),
                "{raw}"
            );
        }
    }
}
