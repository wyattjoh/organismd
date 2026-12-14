//! Generate the private R2 protocol Worker and its single S3 outbound target.

use std::path::PathBuf;

use serde_json::{Value, json};

use super::{WorkerInput, array};
use crate::workerd_capnp::{service, worker};

#[cfg(test)]
mod tests;

pub(super) const PROXY: &str = "__organism-r2";
const STORE: &str = "__organism-r2-store";
const CREDENTIALS: &str = "__organism-r2-credentials";
const MODULE: &str = include_str!("r2.js");

pub(crate) struct R2Store {
    pub endpoint: Option<String>,
    pub bucket: String,
    pub prefix: String,
    pub region: String,
    /// The directory holding the Instance's `aws-credentials` file, which
    /// the proxy reads on each request so a rotation by rename reaches it
    /// with no restart.
    pub credentials_dir: PathBuf,
}

pub(super) fn bindings<'a>(worker: &WorkerInput<'a>) -> Result<&'a [Value], String> {
    array(worker.artifact.config.get("r2_buckets"), "r2_buckets")
}

pub(super) fn service_count(workers: &[WorkerInput<'_>]) -> Result<usize, String> {
    let mut count = 0;
    for worker in workers {
        if !bindings(worker)?.is_empty() {
            if worker.artifact.module.is_none() {
                return Err("r2_buckets needs a Worker, but there is no main".into());
            }
            count = 3;
        }
    }
    Ok(count)
}

pub(super) fn private_service(name: &str) -> bool {
    matches!(name, PROXY | STORE | CREDENTIALS)
}

pub(super) fn write_binding(
    mut binding: worker::binding::Builder<'_>,
    item: &Value,
) -> Result<(), String> {
    let name = item
        .get("binding")
        .and_then(Value::as_str)
        .ok_or("r2_buckets[].binding must be a string")?;
    let bucket = bucket_identity(item)?;
    if ["jurisdiction", "storage_class"]
        .iter()
        .any(|field| item.get(field).is_some())
    {
        return Err("R2 bucket jurisdictions and storage classes are not supported".into());
    }
    binding.set_name(name);
    let mut target = binding.init_r2_bucket();
    target.set_name(PROXY);
    target.init_props().set_json(props(bucket));
    Ok(())
}

pub(super) fn props(bucket: &str) -> String {
    json!({"bucket_name": bucket}).to_string()
}

pub(super) fn bucket_identity(item: &Value) -> Result<&str, String> {
    item.get("bucket_name")
        .and_then(Value::as_str)
        .filter(|name| {
            !name.is_empty()
                && !matches!(*name, "." | "..")
                && !name.contains(['/', '\\'])
                && !name.chars().any(char::is_control)
        })
        .ok_or_else(|| "r2_buckets[].bucket_name must be a nonempty path segment".into())
}

pub(super) fn write_services(
    services: &mut capnp::struct_list::Builder<'_, service::Owned>,
    at: usize,
    store: &R2Store,
    redact: bool,
) -> Result<(), String> {
    let default_endpoint = format!("https://s3.{}.amazonaws.com", store.region);
    let endpoint = reqwest::Url::parse(store.endpoint.as_deref().unwrap_or(&default_endpoint))
        .ok()
        .filter(|url| {
            matches!(url.scheme(), "http" | "https")
                && url.host_str().is_some()
                && url.username().is_empty()
                && url.password().is_none()
                && url.query().is_none()
                && url.fragment().is_none()
                && url.path() == "/"
        })
        .ok_or("R2 storage endpoint must be an HTTP(S) origin without credentials")?;
    let host = endpoint.host_str().expect("validated origin host");
    let port = endpoint.port_or_known_default().expect("HTTP(S) port");
    let mut outbound = services.reborrow().get((at + 1) as u32);
    outbound.set_name(STORE);
    let mut external = outbound.init_external();
    external.set_address(format!("{host}:{port}"));
    if endpoint.scheme() == "https" {
        let mut https = external.init_https();
        https.set_certificate_host(host.trim_matches(['[', ']']));
        https.init_tls_options().set_trust_browser_cas(true);
    } else {
        external.init_http();
    }

    // The proxy reads the App's credentials file on each request, through a
    // read-only disk service, so a rotation by rename reaches it with no
    // restart and no secret sits in the Config.
    let path = if redact {
        PathBuf::from("<credentials>")
    } else {
        store.credentials_dir.clone()
    };
    let mut disk = services.reborrow().get((at + 2) as u32);
    disk.set_name(CREDENTIALS);
    let mut disk_config = disk.init_disk();
    disk_config.set_path(path.to_string_lossy());
    disk_config.set_writable(false);
    let mut service = services.reborrow().get(at as u32);
    service.set_name(PROXY);
    let mut proxy = service.init_worker();
    proxy.set_compatibility_date("2026-11-17");
    proxy.reborrow().init_global_outbound().set_name(STORE);
    let mut modules = proxy.reborrow().init_modules(1);
    let mut module = modules.reborrow().get(0);
    module.set_name("r2.js");
    module.set_es_module(MODULE);
    let settings = [
        ("ORIGIN", endpoint.as_str().trim_end_matches('/')),
        ("REGION", store.region.as_str()),
        ("BUCKET", store.bucket.as_str()),
        ("APP", store.prefix.as_str()),
    ];
    let mut bindings = proxy.init_bindings(settings.len() as u32 + 1);
    for (index, (name, value)) in settings.into_iter().enumerate() {
        let mut binding = bindings.reborrow().get(index as u32);
        binding.set_name(name);
        binding.set_text(value);
    }
    let mut credentials = bindings.get(settings.len() as u32);
    credentials.set_name("CREDENTIALS");
    credentials.init_service().set_name(CREDENTIALS);
    Ok(())
}
