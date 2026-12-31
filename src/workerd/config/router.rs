//! The internal public socket target. No Artifact or Worker view represents it.

use std::collections::BTreeMap;

use serde::Serialize;
use serde_json::json;

use super::WorkerInput;
use crate::workerd_capnp::service;

pub(crate) const SERVICE: &str = "__organism-router";

/// The entrypoint the public socket names while spans are recorded. workerd
/// traces no invocation of an entrypoint called `test`, so what the router
/// calls has no parent span: that is how a request from outside is told from a
/// service binding (ADR 0036). No App can see or choose it.
pub(crate) const UNTRACED_ENTRYPOINT: &str = "test";

macro_rules! untraced_export {
    () => {
        "\nexport { default as test } from \"router.js\";\n"
    };
}

pub(crate) struct RouterPlan<'a> {
    pub app: &'a str,
    pub default_script: &'a str,
    pub services: BTreeMap<&'a str, &'a str>,
    pub hostnames: BTreeMap<&'a str, &'a str>,
    // An entry for every Worker, even if it has no ingress route or policy.
    pub policies: BTreeMap<&'a str, Option<&'a str>>,
    pub max_request_body_bytes: u64,
    /// The Workers whose addresses each have a listener, in address order.
    pub addresses: Vec<&'a str>,
}

#[derive(Serialize)]
struct AccessEntry<'a> {
    script: &'a str,
    policy: Option<&'a str>,
}

fn binding(script: &str) -> String {
    format!("WORKER_{script}")
}

/// The name of the socket of Worker `script`'s own address.
pub(crate) fn address_socket(script: &str) -> String {
    format!("address-{script}")
}

/// The service behind the listener of Worker `script`'s own address.
pub(super) fn address_service(script: &str) -> String {
    format!("__organism-address-{script}")
}

impl RouterPlan<'_> {
    /// The service that leads to Worker `script` alone, whatever the Host: the
    /// Router with no route and no other Worker, so the Access gate and the
    /// body limit are the Router's own.
    pub(super) fn write_address(
        &self,
        service: service::Builder<'_>,
        script: &str,
        workers: &[WorkerInput<'_>],
        recorded: bool,
    ) -> Result<(), String> {
        let missing = || format!("no Worker {script:?} for its address");
        let (&script, &policy) = self.policies.get_key_value(script).ok_or_else(missing)?;
        let index =
            (workers.iter().position(|worker| worker.script == script)).ok_or_else(missing)?;
        let own = RouterPlan {
            app: self.app,
            default_script: script,
            services: BTreeMap::new(),
            hostnames: BTreeMap::new(),
            policies: BTreeMap::from([(script, policy)]),
            max_request_body_bytes: self.max_request_body_bytes,
            addresses: Vec::new(),
        };
        own.write_as(
            &address_service(script),
            service,
            &workers[index..=index],
            recorded,
        );
        Ok(())
    }

    pub(super) fn write(
        &self,
        service: service::Builder<'_>,
        workers: &[WorkerInput<'_>],
        recorded: bool,
    ) {
        self.write_as(SERVICE, service, workers, recorded);
    }

    fn write_as(
        &self,
        name: &str,
        mut service: service::Builder<'_>,
        workers: &[WorkerInput<'_>],
        recorded: bool,
    ) {
        service.set_name(name);
        let mut router = service.init_worker();
        router.set_compatibility_date("2026-09-01");
        let mut module = router.reborrow().init_modules(1).get(0);
        module.set_name("router.js");
        if recorded {
            module.set_es_module(concat!(include_str!("router.js"), untraced_export!()));
        } else {
            module.set_es_module(include_str!("router.js"));
        }

        let bind_routes = |routes: &BTreeMap<&str, &str>| {
            routes
                .iter()
                .map(|(&host, &script)| (host.to_owned(), binding(script)))
                .collect::<BTreeMap<_, _>>()
        };
        let routes = json!({
            "defaultScript": binding(self.default_script),
            "services": bind_routes(&self.services),
            "hostnames": bind_routes(&self.hostnames),
        });
        let access = self
            .policies
            .iter()
            .map(|(&script, &policy)| (binding(script), AccessEntry { script, policy }))
            .collect::<BTreeMap<_, _>>();
        let mut bindings = router.init_bindings(3 + workers.len() as u32);
        for (index, (name, value)) in [
            ("ROUTES", routes),
            (
                "ACCESS",
                json!({"version": 1, "app": self.app, "bindings": access}),
            ),
            ("MAX_REQUEST_BODY_BYTES", json!(self.max_request_body_bytes)),
        ]
        .into_iter()
        .enumerate()
        {
            let mut entry = bindings.reborrow().get(index as u32);
            entry.set_name(name);
            if name == "MAX_REQUEST_BODY_BYTES" {
                entry.set_json(value.to_string());
            } else {
                // The strict Access decoder expects JSON text, including for the compiled IR.
                entry.set_text(value.to_string());
            }
        }
        for (index, worker) in workers.iter().enumerate() {
            let mut entry = bindings.reborrow().get(3 + index as u32);
            entry.set_name(binding(worker.script));
            let mut target = entry.init_service();
            if worker.artifact.config.contains_key("assets") {
                target.set_name(super::asset_service_name(worker.script));
            } else {
                target.set_name(worker.script);
            }
        }
    }
}
