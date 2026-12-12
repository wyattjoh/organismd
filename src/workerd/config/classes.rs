//! Workerd class preflight from Commit Artifacts and acknowledged Registry keys.

use std::collections::{BTreeMap, BTreeSet};

use serde::Deserialize;

use super::{WorkerInput, durable_object_bindings};
use crate::app_config::{
    ClassId, ClassKeys, RequestedClass, resolve_class_keys, validate_class_requests,
};

#[derive(Debug)]
pub(crate) struct ClassPlan {
    pub(crate) class_keys: ClassKeys,
    pub(crate) assignments: BTreeMap<ClassId, String>,
    pub(super) sqlite: BTreeSet<ClassId>,
    acknowledged_moves: BTreeMap<ClassId, ClassId>,
}

impl ClassPlan {
    pub(crate) fn retain_sqlite(&mut self, keys: &BTreeSet<String>) {
        self.sqlite.extend(
            self.assignments
                .iter()
                .filter_map(|(id, key)| keys.contains(key).then_some(id.clone())),
        );
    }

    pub(crate) fn sqlite_keys(&self) -> impl Iterator<Item = &String> {
        self.sqlite.iter().filter_map(|id| self.assignments.get(id))
    }
}

/// Resolve an incoming Commit without touching its Instance or Registry record.
/// A Roll can compare the effective assignments with `restore_class_plan`
/// for its acknowledged Commit before deciding which Instance to stop.
pub(crate) fn preflight_class_update(
    workers: &[WorkerInput<'_>],
    held: &ClassKeys,
) -> Result<ClassPlan, String> {
    preflight_class_roll(workers, held, None)
}

/// Resolve a Roll using only the restored current Commit of this App as
/// evidence that a transition was already applied.
pub(crate) fn preflight_class_roll(
    workers: &[WorkerInput<'_>],
    held: &ClassKeys,
    previous: Option<&ClassPlan>,
) -> Result<ClassPlan, String> {
    let (mut requested, sqlite) = declarations(workers)?;
    if let Some(previous) = previous {
        // Validate all claims together before removing any settled edge.
        validate_class_requests(&requested)?;
        for class in &mut requested {
            let Some(from) = &class.renamed_from else {
                continue;
            };
            if previous.acknowledged_moves.get(&class.id) != Some(from) {
                continue;
            }
            if previous.assignments.get(&class.id) != held.get(&class.id)
                || held.get(from).is_some()
            {
                return Err(format!(
                    "Durable Object move to {} in Worker {} no longer matches its recorded assignments",
                    class.id.class_name, class.id.script
                ));
            }
            class.renamed_from = None;
        }
    }
    let (class_keys, assignments) = resolve_class_keys(held, &requested)?;
    Ok(ClassPlan {
        class_keys,
        assignments,
        sqlite,
        acknowledged_moves: BTreeMap::new(),
    })
}

/// Resolve only settled assignments. The recorded Artifact still contains
/// its Commit's operations, but their sources need not be held any longer.
pub(crate) fn restore_class_plan(
    workers: &[WorkerInput<'_>],
    held: &ClassKeys,
) -> Result<ClassPlan, String> {
    let (mut requested, sqlite) = declarations(workers)?;
    validate_class_requests(&requested)?;
    let mut acknowledged_moves = BTreeMap::new();
    for class in &mut requested {
        if held.get(&class.id).is_none() {
            return Err(format!(
                "workerd Commit does not match its recorded class keys: missing {} in Worker {}",
                class.id.class_name, class.id.script
            ));
        }
        if let Some(from) = class.renamed_from.take() {
            acknowledged_moves.insert(class.id.clone(), from);
        }
    }
    let (class_keys, assignments) = resolve_class_keys(held, &requested)?;
    Ok(ClassPlan {
        class_keys,
        assignments,
        sqlite,
        acknowledged_moves,
    })
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Step {
    #[serde(rename = "tag")]
    _tag: Option<String>,
    #[serde(default)]
    new_classes: Vec<String>,
    #[serde(default)]
    new_sqlite_classes: Vec<String>,
    #[serde(default)]
    renamed_classes: Vec<Rename>,
    #[serde(default)]
    transferred_classes: Vec<Transfer>,
    #[serde(default)]
    deleted_classes: Vec<String>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Rename {
    from: String,
    to: String,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Transfer {
    from: String,
    from_script: String,
    to: String,
}

fn declarations(
    workers: &[WorkerInput<'_>],
) -> Result<(Vec<RequestedClass>, BTreeSet<ClassId>), String> {
    let mut requested = Vec::new();
    let mut sqlite = BTreeSet::new();
    let mut remote = BTreeSet::new();
    for worker in workers {
        read_worker(worker, &mut requested, &mut sqlite, &mut remote)
            .map_err(|error| format!("Worker {}: {error}", worker.script))?;
    }
    let hosted: BTreeSet<_> = requested.iter().map(|class| &class.id).collect();
    if let Some(id) = remote.iter().find(|id| !hosted.contains(id)) {
        return Err(format!(
            "Durable Object binding targets class {} not hosted by Worker {}",
            id.class_name, id.script
        ));
    }
    Ok((requested, sqlite))
}

fn read_worker(
    worker: &WorkerInput<'_>,
    requested: &mut Vec<RequestedClass>,
    sqlite: &mut BTreeSet<ClassId>,
    remote: &mut BTreeSet<ClassId>,
) -> Result<(), String> {
    let mut hosted = BTreeMap::new();
    for binding in durable_object_bindings(worker.artifact)? {
        let name = binding
            .get("class_name")
            .and_then(serde_json::Value::as_str)
            .ok_or("durable_objects.bindings[].class_name must be a string")?;
        validate_class_name(name)?;
        if let Some(script) = binding.get("script_name") {
            let script = script
                .as_str()
                .ok_or("durable_objects.bindings[].script_name must be a string")?;
            remote.insert(ClassId::new(script, name));
        } else {
            hosted.insert(name.to_owned(), None);
        }
    }
    let steps: Vec<Step> = worker
        .artifact
        .config
        .get("migrations")
        .map(Vec::deserialize)
        .transpose()
        .map_err(|error| format!("config.migrations: {error}"))?
        .unwrap_or_default();
    let mut declared_storage = BTreeSet::new();
    for step in steps {
        if !step.deleted_classes.is_empty() {
            return Err("config.migrations.deleted_classes is unsupported; omit retired bindings to keep their keys".into());
        }
        for (name, enable_sql) in step
            .new_classes
            .into_iter()
            .map(|name| (name, false))
            .chain(step.new_sqlite_classes.into_iter().map(|name| (name, true)))
        {
            if !hosted.contains_key(&name) {
                return Err(format!(
                    "config.migrations storage class {name:?} is not hosted by this Worker"
                ));
            }
            if !declared_storage.insert(name.clone()) {
                return Err(format!(
                    "config.migrations declares storage for class {name:?} more than once"
                ));
            }
            if enable_sql {
                sqlite.insert(ClassId::new(worker.script, name));
            }
        }
        for Rename { from, to } in step.renamed_classes {
            record_transition(&mut hosted, &to, ClassId::new(worker.script, from))?;
        }
        for Transfer {
            from,
            from_script,
            to,
        } in step.transferred_classes
        {
            crate::app::validate_name(&from_script).map_err(|error| {
                format!("config.migrations.transferred_classes[].from_script: {error}")
            })?;
            if from_script == worker.script {
                return Err("config.migrations.transferred_classes requires a different from_script; use renamed_classes within one Worker".into());
            }
            record_transition(&mut hosted, &to, ClassId::new(from_script, from))?;
        }
    }
    requested.extend(
        hosted
            .into_iter()
            .map(|(name, renamed_from)| RequestedClass {
                id: ClassId::new(worker.script, name),
                renamed_from,
            }),
    );
    Ok(())
}

fn record_transition(
    hosted: &mut BTreeMap<String, Option<ClassId>>,
    to: &str,
    from: ClassId,
) -> Result<(), String> {
    validate_class_name(&from.class_name)?;
    let source = hosted.get_mut(to).ok_or_else(|| {
        format!("config.migrations target class {to:?} is not hosted by this Worker")
    })?;
    if source.is_some() {
        return Err(format!(
            "config.migrations targets class {to:?} more than once"
        ));
    }
    *source = Some(from);
    Ok(())
}

fn validate_class_name(name: &str) -> Result<(), String> {
    if name.is_empty() || name.contains('/') || name.chars().any(char::is_control) {
        return Err(format!("invalid Durable Object class name {name:?}"));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use serde_json::{Value, json};

    use super::*;
    use crate::artifact::Artifact;

    fn artifact(class: &str, migrations: Value) -> Artifact {
        serde_json::from_value(json!({
            "module": { "name": "worker.js", "content": "export default {};" },
            "config": {
                "durable_objects": { "bindings": [{ "name":"OBJECT", "class_name":class }] },
                "migrations": migrations,
            },
        }))
        .unwrap()
    }

    #[test]
    fn artifact_transitions_carry_registry_keys_and_restore_does_not_replay_them() {
        let initial_keys = ClassKeys(BTreeMap::from([
            ("4:shop:Old".into(), "cells:v1:4:shop:Old".into()),
            ("4:shop:Retired".into(), "cells:v1:4:shop:Retired".into()),
        ]));
        let renamed = artifact(
            "New",
            json!([{
                "tag":"rename", "renamed_classes":[{"from":"Old","to":"New"}], "new_sqlite_classes":["New"],
            }]),
        );
        let next = [WorkerInput {
            script: "shop",
            artifact: &renamed,
        }];
        let rename = preflight_class_update(&next, &initial_keys).unwrap();
        assert_eq!(
            rename.class_keys.0,
            BTreeMap::from([
                ("4:shop:New".into(), "cells:v1:4:shop:Old".into()),
                ("4:shop:Retired".into(), "cells:v1:4:shop:Retired".into()),
            ])
        );
        let restored = restore_class_plan(&next, &rename.class_keys).unwrap();
        assert_eq!(restored.assignments, rename.assignments);
        assert_eq!(restored.class_keys.0, rename.class_keys.0);
        assert!(restored.sqlite.contains(&ClassId::new("shop", "New")));
        assert!(preflight_class_update(&next, &rename.class_keys).is_err());
        assert!(restore_class_plan(&next, &initial_keys).is_err());

        let transferred = artifact(
            "Moved",
            json!([{
                "tag":"transfer", "transferred_classes":[{"from":"New","from_script":"shop","to":"Moved"}],
            }]),
        );
        let next = [WorkerInput {
            script: "jobs",
            artifact: &transferred,
        }];
        let transfer = preflight_class_update(&next, &rename.class_keys).unwrap();
        assert_eq!(
            transfer.assignments[&ClassId::new("jobs", "Moved")],
            "cells:v1:4:shop:Old"
        );
        let restored = restore_class_plan(&next, &transfer.class_keys).unwrap();
        assert_eq!(restored.assignments, transfer.assignments);
        assert_eq!(restored.class_keys.0, transfer.class_keys.0);

        let reintroduced = artifact("Old", json!([]));
        let error = preflight_class_update(
            &[WorkerInput {
                script: "shop",
                artifact: &reintroduced,
            }],
            &transfer.class_keys,
        )
        .unwrap_err();
        assert!(error.contains("held by 4:jobs:Moved"), "{error}");
    }
}
