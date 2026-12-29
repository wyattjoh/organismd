//! Deterministic App Config inputs and Durable Object namespace identity.
//!
//! The production encoder is deliberately independent of Instance activation;
//! callers provide Registry records and their content-addressed Artifacts.

use std::collections::{BTreeMap, BTreeSet, HashMap};

use serde::{Deserialize, Serialize};

/// App-local Durable Object namespace identity, keyed by hosting Worker and class.
#[derive(Clone, Debug, Eq, Ord, PartialEq, PartialOrd, Deserialize, Serialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct ClassId {
    pub script: String,
    pub class_name: String,
}

impl ClassId {
    pub fn new(script: impl Into<String>, class_name: impl Into<String>) -> Self {
        Self {
            script: script.into(),
            class_name: class_name.into(),
        }
    }

    fn registry_key(&self) -> String {
        format!("{}:{}:{}", self.script.len(), self.script, self.class_name)
    }
}

/// A class requested by an Artifact. `renamed_from` carries the old class's
/// key through a rename or Worker transfer rather than deriving a new one.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct RequestedClass {
    pub id: ClassId,
    pub renamed_from: Option<ClassId>,
}

/// Unique key assignment plus current classes, including held retired keys.
#[derive(Clone, Debug, Default, Deserialize, Serialize)]
#[serde(transparent)]
pub struct ClassKeys(pub BTreeMap<String, String>);

impl ClassKeys {
    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }

    pub(crate) fn get(&self, class: &ClassId) -> Option<&String> {
        self.0.get(&class.registry_key())
    }

    /// Held classes, including retired classes, without their storage keys.
    pub(crate) fn holders(&self) -> impl Iterator<Item = ClassId> + '_ {
        self.0.keys().filter_map(|key| {
            let (len, rest) = key.split_once(':')?;
            let len: usize = len.parse().ok()?;
            let script = rest.get(..len)?;
            let class_name = rest.get(len..)?.strip_prefix(':')?;
            Some(ClassId::new(script, class_name))
        })
    }
}

/// Bundled namespaces are fixed and outside the App class-key namespace.
pub const BUNDLED_KV_KEY: &str = "organism:kv";
pub const BUNDLED_D1_KEY: &str = "organism:d1";
pub const BUNDLED_QUEUES_KEY: &str = "organism:queues";
pub const BUNDLED_CRON_KEY: &str = "organism:cron";
/// Workerd service names with this prefix are reserved for generated services.
pub const RESERVED_SERVICE_PREFIX: &str = "__organism-";

/// Refuses an App Worker name in organismd's generated-service namespace.
pub fn validate_worker_service_name(name: &str) -> Result<(), String> {
    if name.starts_with(RESERVED_SERVICE_PREFIX) {
        Err(format!(
            "Worker service name {name:?} uses reserved prefix {RESERVED_SERVICE_PREFIX:?}"
        ))
    } else {
        Ok(())
    }
}

/// Resolves classes deterministically while retaining every previously held key.
///
/// A renamed class retains its prior key. A new class may not claim any key
/// already held by a different class, including a retired class. The caller
/// stores the returned map in the Registry in the same transaction as the
/// resulting Version.
pub fn resolve_class_keys(
    held: &ClassKeys,
    requested: &[RequestedClass],
) -> Result<(ClassKeys, BTreeMap<ClassId, String>), String> {
    validate_class_requests(requested)?;
    let mut next = held.clone();
    let mut current = BTreeMap::new();
    // The classes holding each key, so finding another holder is a lookup.
    let mut holders = HashMap::<String, BTreeSet<String>>::new();
    for (identity, key) in &held.0 {
        (holders.entry(key.clone()).or_default()).insert(identity.clone());
    }

    for class in requested {
        if let Some(from) = &class.renamed_from
            && held.get(from).is_none()
        {
            return Err(format!(
                "Durable Object rename source {} in Worker {} is not recorded in the Registry",
                from.class_name, from.script
            ));
        }
    }

    for class in requested {
        let direct = held.get(&class.id);
        let carried = class.renamed_from.as_ref().and_then(|from| held.get(from));
        if let (Some(direct), Some(carried)) = (direct, carried)
            && direct != carried
        {
            return Err(format!(
                "Durable Object class {} in Worker {} would change its recorded uniqueKey",
                class.id.class_name, class.id.script
            ));
        }
        let key = direct
            .or(carried)
            .cloned()
            .unwrap_or_else(|| derive_unique_key(&class.id));

        if let Some(from) = &class.renamed_from {
            let source = from.registry_key();
            if let Some(released) = next.0.remove(&source)
                && let Some(holding) = holders.get_mut(&released)
            {
                holding.remove(&source);
            }
        }
        let identity = class.id.registry_key();
        let holding = holders.entry(key.clone()).or_default();
        if let Some(holder) = holding.iter().find(|holder| **holder != identity) {
            return Err(format!(
                "Durable Object uniqueKey {key:?} for {} in Worker {} is held by {holder}",
                class.id.class_name, class.id.script
            ));
        }
        if key.starts_with("organism:") {
            return Err(format!(
                "Durable Object uniqueKey {key:?} for {} in Worker {} uses a reserved bundled key",
                class.id.class_name, class.id.script
            ));
        }
        holding.insert(identity.clone());
        next.0.insert(identity, key.clone());
        current.insert(class.id.clone(), key);
    }

    Ok((next, current))
}

/// Validates the entire declaration before settled moves can be filtered out.
pub(crate) fn validate_class_requests(requested: &[RequestedClass]) -> Result<(), String> {
    let mut requested_ids = BTreeSet::new();
    let mut transfers = BTreeSet::<ClassId>::new();

    for class in requested {
        if !requested_ids.insert(class.id.clone()) {
            return Err(format!(
                "Durable Object class {} in Worker {} is declared more than once",
                class.id.class_name, class.id.script
            ));
        }
    }

    for class in requested {
        if let Some(from) = &class.renamed_from {
            if from == &class.id {
                return Err(format!(
                    "Durable Object class {} in Worker {} cannot be renamed from itself",
                    class.id.class_name, class.id.script
                ));
            }
            if !transfers.insert(from.clone()) {
                return Err(format!(
                    "Durable Object class {} in Worker {} is transferred more than once",
                    from.class_name, from.script
                ));
            }
            if requested_ids.contains(from) {
                return Err(format!(
                    "Durable Object rename source and renamed target are both live: {} in Worker {}",
                    from.class_name, from.script
                ));
            }
        }
    }

    Ok(())
}

/// ADR 0025's class key. `str::len()` is UTF-8 byte length.
pub fn derive_unique_key(class: &ClassId) -> String {
    format!(
        "cells:v1:{}:{}:{}",
        class.script.len(),
        class.script,
        class.class_name
    )
}

/// Stable workerd namespace for a named Workflow.
pub fn workflow_unique_key(name: &str) -> String {
    format!("miniflare-workflows-{name}")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn derives_class_keys_using_utf8_byte_length() {
        let class = ClassId::new("shop", "Counter");
        assert_eq!(derive_unique_key(&class), "cells:v1:4:shop:Counter");
        let unicode = ClassId::new("é", "Counter");
        assert_eq!(derive_unique_key(&unicode), "cells:v1:2:é:Counter");
    }

    #[test]
    fn persists_keys_and_carries_them_across_renames_and_worker_transfers() {
        let a = ClassId::new("shop", "Counter");
        let b = ClassId::new("shop", "CounterV2");
        let c = ClassId::new("api", "CounterV2");
        let (held, first) = resolve_class_keys(
            &ClassKeys::default(),
            &[RequestedClass {
                id: a.clone(),
                renamed_from: None,
            }],
        )
        .unwrap();
        let original = first[&a].clone();
        assert_eq!(held.0[&a.registry_key()], original);
        let encoded = serde_json::to_string(&held).unwrap();
        let decoded: ClassKeys = serde_json::from_str(&encoded).unwrap();
        assert_eq!(decoded.0[&a.registry_key()], original);
        let (held, renamed) = resolve_class_keys(
            &held,
            &[RequestedClass {
                id: b.clone(),
                renamed_from: Some(a.clone()),
            }],
        )
        .unwrap();
        assert_eq!(renamed[&b], original);
        assert_eq!(
            held.0.len(),
            1,
            "a transferred key has exactly one Registry holder"
        );
        assert_eq!(held.0[&b.registry_key()], original);
        let (_, transferred) = resolve_class_keys(
            &held,
            &[RequestedClass {
                id: c.clone(),
                renamed_from: Some(b.clone()),
            }],
        )
        .unwrap();
        assert_eq!(transferred[&c], original);
    }

    #[test]
    fn chained_renames_move_the_single_key_holder_forward() {
        let a = ClassId::new("shop", "Counter");
        let b = ClassId::new("shop", "CounterV2");
        let c = ClassId::new("api", "CounterV3");
        let (held, _) = resolve_class_keys(
            &ClassKeys::default(),
            &[RequestedClass {
                id: a.clone(),
                renamed_from: None,
            }],
        )
        .unwrap();
        let (held, _) = resolve_class_keys(
            &held,
            &[RequestedClass {
                id: b.clone(),
                renamed_from: Some(a.clone()),
            }],
        )
        .unwrap();
        let expected_key = derive_unique_key(&a);
        assert_eq!(
            held.0,
            BTreeMap::from([(b.registry_key(), expected_key.clone())])
        );
        let (held, current) = resolve_class_keys(
            &held,
            &[RequestedClass {
                id: c.clone(),
                renamed_from: Some(b.clone()),
            }],
        )
        .unwrap();
        assert_eq!(
            held.0,
            BTreeMap::from([(c.registry_key(), expected_key.clone())])
        );
        assert_eq!(current[&c], expected_key);
    }

    #[test]
    fn refuses_both_live_source_and_renamed_target_independent_of_order() {
        let a = ClassId::new("shop", "Counter");
        let b = ClassId::new("shop", "CounterV2");
        let held = ClassKeys(BTreeMap::from([(a.registry_key(), derive_unique_key(&a))]));
        let source = RequestedClass {
            id: a,
            renamed_from: None,
        };
        let target = RequestedClass {
            id: b,
            renamed_from: Some(ClassId::new("shop", "Counter")),
        };
        for requested in [
            [source.clone(), target.clone()],
            [target.clone(), source.clone()],
        ] {
            let error = resolve_class_keys(&held, &requested).unwrap_err();
            assert!(
                error.contains("source and renamed target are both live"),
                "{error}"
            );
        }
    }

    #[test]
    fn refuses_an_explicit_rename_source_not_held_by_the_registry() {
        let unknown = ClassId::new("shop", "NeverRecorded");
        let target = ClassId::new("shop", "Counter");
        let error = resolve_class_keys(
            &ClassKeys::default(),
            &[RequestedClass {
                id: target,
                renamed_from: Some(unknown),
            }],
        )
        .unwrap_err();
        assert!(error.contains("rename source"), "{error}");
        assert!(error.contains("not recorded"), "{error}");
    }

    #[test]
    fn persists_distinct_class_identities_without_delimiter_collisions() {
        let first = ClassId::new("a:b", "c");
        let second = ClassId::new("a", "b:c");
        let (held, keys) = resolve_class_keys(
            &ClassKeys::default(),
            &[
                RequestedClass {
                    id: first.clone(),
                    renamed_from: None,
                },
                RequestedClass {
                    id: second.clone(),
                    renamed_from: None,
                },
            ],
        )
        .unwrap();
        assert_eq!(keys.len(), 2);
        assert_ne!(keys[&first], keys[&second]);
        assert_eq!(held.0.len(), 2);
    }

    #[test]
    fn refuses_reusing_a_key_held_by_a_retired_class() {
        let old = ClassId::new("shop", "Counter");
        let new = ClassId::new("shop", "CounterV2");
        let held = ClassKeys(BTreeMap::from([
            (old.registry_key(), "cells:v1:4:shop:Counter".into()),
            (new.registry_key(), "cells:v1:4:shop:Counter".into()),
        ]));
        let attempt = ClassId::new("shop", "Counter");
        let error = resolve_class_keys(
            &held,
            &[RequestedClass {
                id: attempt,
                renamed_from: None,
            }],
        )
        .unwrap_err();
        assert!(error.contains("held by"), "{error}");
        assert!(error.contains("CounterV2"), "{error}");
    }

    #[test]
    fn refuses_key_change_duplicate_class_and_bundled_namespace_collision() {
        let id = ClassId::new("shop", "Counter");
        let renamed = ClassId::new("shop", "CounterV2");
        let held = ClassKeys(BTreeMap::from([
            (id.registry_key(), derive_unique_key(&id)),
            (renamed.registry_key(), "changed-key".into()),
        ]));
        let error = resolve_class_keys(
            &held,
            &[RequestedClass {
                id: renamed,
                renamed_from: Some(id.clone()),
            }],
        )
        .unwrap_err();
        assert!(error.contains("change its recorded uniqueKey"), "{error}");

        let repeated = RequestedClass {
            id: id.clone(),
            renamed_from: None,
        };
        assert!(resolve_class_keys(&ClassKeys::default(), &[repeated.clone(), repeated]).is_err());

        let reserved = ClassKeys(BTreeMap::from([(id.registry_key(), BUNDLED_KV_KEY.into())]));
        assert!(
            resolve_class_keys(
                &reserved,
                &[RequestedClass {
                    id,
                    renamed_from: None
                }]
            )
            .unwrap_err()
            .contains("reserved bundled key")
        );
    }

    #[test]
    fn reserves_bundled_keys_and_refuses_duplicate_workflow_names() {
        assert_eq!(BUNDLED_KV_KEY, "organism:kv");
        assert_eq!(BUNDLED_D1_KEY, "organism:d1");
        assert_eq!(BUNDLED_QUEUES_KEY, "organism:queues");
        assert_eq!(BUNDLED_CRON_KEY, "organism:cron");
        assert_eq!(workflow_unique_key("orders"), "miniflare-workflows-orders");
        assert!(validate_worker_service_name("shop").is_ok());
        assert!(
            validate_worker_service_name("__organism-router")
                .unwrap_err()
                .contains("reserved prefix")
        );
    }
}
