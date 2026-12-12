//! The private Operator Worker. Its service bindings select only D1
//! identities from this App Config, using the same props as the Workers.

use std::collections::BTreeMap;

use super::{D1_SERVICE, WorkerInput};

pub(crate) const SERVICE: &str = "__organism-operator";

pub(super) type Databases<'a> = BTreeMap<&'a str, &'a str>;

pub(super) fn databases<'a>(workers: &'a [WorkerInput<'_>]) -> Result<Databases<'a>, String> {
    let mut databases = BTreeMap::new();
    for worker in workers {
        for db in crate::artifact::d1::declared(&worker.artifact.config)? {
            let carries_files = worker.artifact.d1_migrations.iter().any(|file| {
                file.name
                    .rsplit_once('/')
                    .is_some_and(|(dir, _)| dir == db.dir)
            });
            // A Worker which supplies migrations defines this database's history.
            if carries_files {
                databases.insert(db.identity, db.table);
            } else {
                databases.entry(db.identity).or_insert(db.table);
            }
        }
    }
    Ok(databases)
}

pub(super) fn write(
    mut service: crate::workerd_capnp::service::Builder<'_>,
    databases: Databases<'_>,
) {
    service.set_name(SERVICE);
    let mut worker = service.init_worker();
    worker.reborrow().set_compatibility_date("2026-01-01");
    let mut module = worker.reborrow().init_modules(1).get(0);
    module.set_name("operator.js");
    module.set_es_module(include_str!("operator.js"));
    let mut bindings = worker.init_bindings((databases.len() + 1) as u32);
    let entries: Vec<_> = databases
        .into_iter()
        .enumerate()
        .map(|(index, (identity, table))| {
            let name = format!("D1_{index}");
            let mut binding = bindings.reborrow().get((index + 1) as u32);
            binding.set_name(&name);
            let mut target = binding.init_service();
            target.set_name(D1_SERVICE);
            target
                .init_props()
                .set_json(serde_json::json!({"database": identity}).to_string());
            (identity, (name, table))
        })
        .collect();
    let mut binding = bindings.get(0);
    binding.set_name("DATABASES");
    binding.set_json(serde_json::json!(entries).to_string());
}
