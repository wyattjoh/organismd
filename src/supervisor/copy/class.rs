//! Finding the class to copy in what the App's last Commit deployed.

use super::super::commit::{CommitOrigin, LoadedArtifacts, workerd_worker_scripts};
use super::super::{Error, Supervisor};
use crate::app_config::ClassId;
use crate::registry::{Deployed, Record};
use crate::workerd::config::{WorkerInput, restore_class_plan};

/// A class, and what its objects are opened with.
#[derive(Debug)]
pub(super) struct Class {
    pub id: ClassId,
    /// As recorded: a renamed or moved class keeps its first.
    pub unique_key: String,
    pub sqlite: bool,
    /// Of the class's own Worker.
    pub compatibility_date: String,
    pub compatibility_flags: Vec<String>,
}

impl Supervisor {
    /// The class `name` of the App of `record`, in the Worker `worker` when
    /// it is given, which it must be if several Workers have such a class.
    pub(super) async fn class_to_copy(
        &self,
        record: &Record,
        deployed: &Deployed,
        name: &str,
        worker: Option<&str>,
    ) -> Result<Class, Error> {
        let app = &record.app.name;
        let artifacts = self
            .load_workerd_workers(
                app,
                deployed,
                CommitOrigin::Recorded,
                &mut LoadedArtifacts::new(),
            )
            .await?;
        let workers: Vec<_> = workerd_worker_scripts(app, deployed)?
            .into_iter()
            .zip(&artifacts)
            .map(|(script, artifact)| WorkerInput { script, artifact })
            .collect();
        find(&workers, record, name, worker)
    }
}

fn find(
    workers: &[WorkerInput<'_>],
    record: &Record,
    name: &str,
    worker: Option<&str>,
) -> Result<Class, Error> {
    let app = &record.app.name;
    let mut plan = restore_class_plan(workers, &record.class_keys).map_err(Error::Invalid)?;
    plan.retain_sqlite(&record.sqlite_class_keys);
    let named: Vec<_> = (plan.assignments.iter())
        .filter(|(id, _)| id.class_name == name && worker.is_none_or(|worker| id.script == worker))
        .collect();
    let (id, unique_key) = match named[..] {
        [found] => found,
        [] => {
            let all: Vec<String> = (plan.assignments.keys())
                .map(|id| format!("{} in Worker {}", id.class_name, id.script))
                .collect();
            let all = match all.is_empty() {
                true => "none".to_owned(),
                false => all.join(", "),
            };
            let sought = match worker {
                Some(worker) => format!("{name:?} in Worker {worker:?}"),
                None => format!("{name:?}"),
            };
            return Err(Error::NotFound(format!(
                "App {app} has no Durable Object class {sought}; its classes: {all}"
            )));
        }
        _ => {
            let scripts: Vec<&str> = named.iter().map(|(id, _)| id.script.as_str()).collect();
            return Err(Error::Conflict(format!(
                "App {app} has a Durable Object class {name} in the Workers {}; name one of them",
                scripts.join(" and ")
            )));
        }
    };
    let config = (workers.iter())
        .find(|worker| worker.script == id.script)
        .map(|worker| &worker.artifact.config)
        .expect("a class is in one of the Workers");
    let text = |value: &serde_json::Value| value.as_str().map(str::to_owned);
    let flags = config.get("compatibility_flags");
    Ok(Class {
        sqlite: plan.sqlite_keys().any(|key| key == unique_key),
        unique_key: unique_key.clone(),
        compatibility_date: (config.get("compatibility_date").and_then(text)).ok_or_else(|| {
            Error::Invalid(format!("Worker {} has no compatibility_date", id.script))
        })?,
        compatibility_flags: (flags.and_then(|flags| flags.as_array()).into_iter())
            .flatten()
            .filter_map(text)
            .collect(),
        id: id.clone(),
    })
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;
    use crate::artifact::Artifact;

    fn worker(class: &str, sqlite: bool) -> Artifact {
        let classes = match sqlite {
            true => "new_sqlite_classes",
            false => "new_classes",
        };
        serde_json::from_value(json!({
            "module": { "name": "index.js", "content": "" },
            "config": {
                "compatibility_date": "2026-03-01",
                "compatibility_flags": ["nodejs_compat"],
                "durable_objects": { "bindings": [{ "name": "OBJECTS", "class_name": class }] },
                "migrations": [{ "tag": "v1", classes: [class] }],
            },
        }))
        .unwrap()
    }

    #[test]
    fn a_class_is_found_by_name_and_worker() {
        let artifacts = [worker("Room", true), worker("Room", false)];
        let workers: Vec<_> = ["api", "shop"]
            .into_iter()
            .zip(&artifacts)
            .map(|(script, artifact)| WorkerInput { script, artifact })
            .collect();
        let record: Record = serde_json::from_value(json!({
            "app": { "name": "shop" }, "created": 1, "generation": 0, "port": 1,
            "classKeys": {
                "3:api:Room": "cells:v1:3:old:Room",
                "4:shop:Room": "cells:v1:4:shop:Room",
            },
        }))
        .unwrap();

        let room = find(&workers, &record, "Room", Some("api")).unwrap_or_else(|_| panic!());
        assert_eq!(room.id, ClassId::new("api", "Room"));
        assert_eq!(room.unique_key, "cells:v1:3:old:Room");
        assert_eq!(room.compatibility_date, "2026-03-01");
        assert_eq!(room.compatibility_flags, ["nodejs_compat"]);
        assert!(room.sqlite);
        let room = find(&workers, &record, "Room", Some("shop")).unwrap_or_else(|_| panic!());
        assert!(!room.sqlite);
        assert!(matches!(
            find(&workers, &record, "Room", None),
            Err(Error::Conflict(why)) if why.contains("api and shop")
        ));
        for (class, worker) in [("Rooms", None), ("Room", Some("web"))] {
            assert!(matches!(
                find(&workers, &record, class, worker),
                Err(Error::NotFound(why))
                    if why.contains(class) && why.contains("Room in Worker api, Room in Worker shop")
            ));
        }
    }
}
