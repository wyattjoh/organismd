//! The private Operator Worker only binds resources in this App's Config.

use std::collections::{BTreeMap, BTreeSet};

use serde_json::json;

use super::{D1_SERVICE, KV_SERVICE, WorkerInput, array, kv_identity, r2};

pub(crate) const SERVICE: &str = "__organism-operator";

#[derive(Default)]
pub(super) struct Bindings<'a> {
    databases: BTreeMap<&'a str, &'a str>,
    namespaces: BTreeSet<&'a str>,
    buckets: BTreeSet<&'a str>,
}

impl<'a> Bindings<'a> {
    pub(super) fn collect(workers: &'a [WorkerInput<'_>]) -> Result<Self, String> {
        let mut bindings = Self::default();
        for worker in workers {
            for db in crate::artifact::d1::declared(&worker.artifact.config)? {
                let carries_files = worker.artifact.d1_migrations.iter().any(|file| {
                    file.name
                        .rsplit_once('/')
                        .is_some_and(|(dir, _)| dir == db.dir)
                });
                // A Worker which supplies migrations defines this database's history.
                if carries_files {
                    bindings.databases.insert(db.identity, db.table);
                } else {
                    bindings.databases.entry(db.identity).or_insert(db.table);
                }
            }
            for item in array(worker.artifact.config.get("kv_namespaces"), "kv_namespaces")? {
                bindings.namespaces.insert(kv_identity(item)?.1);
            }
            for item in r2::bindings(worker)? {
                bindings.buckets.insert(r2::bucket_identity(item)?);
            }
        }
        Ok(bindings)
    }
}

pub(super) fn write(
    mut service: crate::workerd_capnp::service::Builder<'_>,
    resources: Bindings<'_>,
) {
    service.set_name(SERVICE);
    let mut worker = service.init_worker();
    worker.reborrow().set_compatibility_date("2026-01-01");
    let mut modules = worker.reborrow().init_modules(2);
    for (index, (name, source)) in [
        ("operator.js", include_str!("operator.js")),
        ("operator-storage.js", include_str!("operator-storage.js")),
    ]
    .into_iter()
    .enumerate()
    {
        let mut module = modules.reborrow().get(index as u32);
        module.set_name(name);
        module.set_es_module(source);
    }
    let count = resources.databases.len() + resources.namespaces.len() + resources.buckets.len();
    let mut bindings = worker.init_bindings((count + 1) as u32);
    let mut index = 1;
    let mut bind = |service: &str, props: String| {
        let name = format!("RESOURCE_{index}");
        let mut binding = bindings.reborrow().get(index);
        index += 1;
        binding.set_name(&name);
        let mut target = binding.init_service();
        target.set_name(service);
        target.init_props().set_json(props);
        name
    };
    let d1: Vec<_> = resources
        .databases
        .into_iter()
        .map(|(identity, table)| {
            let name = bind(D1_SERVICE, json!({"database": identity}).to_string());
            (identity, (name, table))
        })
        .collect();
    let kv: Vec<_> = resources
        .namespaces
        .into_iter()
        .map(|id| (id, bind(KV_SERVICE, json!({"namespace": id}).to_string())))
        .collect();
    let r2: Vec<_> = resources
        .buckets
        .into_iter()
        .map(|bucket| (bucket, bind(r2::PROXY, r2::props(bucket))))
        .collect();
    let mut binding = bindings.get(0);
    binding.set_name("RESOURCES");
    binding.set_json(json!({"d1": d1, "kv": kv, "r2": r2}).to_string());
}
