//! Deterministic App Config production from content-addressed Artifacts.

use std::collections::{BTreeMap, BTreeSet};
use std::net::SocketAddr;
use std::path::{Path, PathBuf};

use capnp::message::{Builder, HeapAllocator};
use serde_json::{Map, Value};
use sha2::{Digest, Sha256};

mod classes;
pub(crate) mod copier;
pub(crate) mod operator;
mod r2;
mod router;
mod secret_bindings;

pub(crate) use self::r2::R2Store;

const CONSOLE_API_SERVICE: &str = "__organism-console-api";
const METRICS_SERVICE: &str = "__organism-metrics";
/// How long a span waits for later ones to share its request.
const METRICS_BATCH_DELAY_MS: u32 = 100;
const CONSOLE_API_BINDING: &str = "__ORGANISM_CONSOLE_API";
/// The explicit network service every App Worker uses as its `globalOutbound`.
const NETWORK_SERVICE: &str = "__organism-network";

pub(crate) use self::classes::{
    ClassPlan, preflight_class_roll, preflight_class_update, restore_class_plan,
};
pub(crate) use self::router::{RouterPlan, SERVICE as ROUTER_SERVICE, address_socket};
use crate::app_config::{ClassId, ClassKeys};
use crate::artifact::{Artifact, assets::Directives};
use crate::secrets::commit_sets::{SecretBinding, SecretBindings};

/// One Worker in an App Config, with its stable service name and Artifact.
pub struct WorkerInput<'a> {
    pub script: &'a str,
    pub artifact: &'a Artifact,
}

/// Inputs needed to generate one App's workerd Config.
pub struct AppConfigInput<'a> {
    pub workers: &'a [WorkerInput<'a>],
    /// Root for per-Worker staged assets: `<root>/<script>/<assets.directory>`.
    /// The caller materializes every content-addressed asset body before Instance launch;
    /// this pure producer only places the resulting path in the Config.
    pub assets_root: &'a Path,
    /// Names of secret vars by `(script, binding)`. Artifact vars have no secret classification;
    /// the caller supplies this explicitly. Commit-only bindings are separate.
    pub secret_vars: &'a BTreeSet<(String, String)>,
}

/// Public and Operator HTTP socket routes.
pub struct SocketBindings<'a> {
    pub public_name: String,
    pub public_service: String,
    pub operator_name: String,
    pub operator_service: String,
    pub(crate) router: Option<&'a RouterPlan<'a>>,
}

impl<'a> SocketBindings<'a> {
    /// The Workers whose addresses each have a socket, in address order.
    fn addresses(&self) -> &[&'a str] {
        self.router.map_or(&[], |router| &router.addresses)
    }
}

impl Default for SocketBindings<'_> {
    fn default() -> Self {
        Self {
            public_name: "public".into(),
            public_service: "shop".into(),
            operator_name: "operator".into(),
            operator_service: "shop".into(),
            router: None,
        }
    }
}

/// workerd Cluster settings that are supplied by the Instance lifecycle.
pub struct ClusterSettings {
    pub bucket: String,
    pub bucket_options: Vec<String>,
    pub key: String,
    /// Per-Instance writable workerd storage root for generated disk services.
    pub storage_root: PathBuf,
    pub(crate) r2_store: Option<R2Store>,
    /// The daemon-owned authenticated TCP listener, only for a granted App.
    pub(crate) console_api: Option<SocketAddr>,
    /// V8 flags for the Instance's Ceiling (`heap_flags`). They never change the Version.
    pub(crate) v8_flags: Vec<String>,
    /// The socket organismd receives this Instance's spans on, or `None` to
    /// export none. It never changes the Version.
    pub(crate) metrics: Option<PathBuf>,
    /// The socket of the App's Outbound filter, for an App that has one.
    pub(crate) outbound: Option<PathBuf>,
}

impl Default for ClusterSettings {
    fn default() -> Self {
        Self {
            bucket: "s3://test-bucket/shop".into(),
            bucket_options: Vec::new(),
            key: "test-cluster-key-that-is-at-least-32-bytes".into(),
            storage_root: "/var/lib/organism/shop".into(),
            r2_store: None,
            console_api: None,
            v8_flags: Vec::new(),
            metrics: None,
            outbound: None,
        }
    }
}

/// A Ceiling below this many megabytes gets `heap_flags`.
const HEAP_FLAGS_BELOW_MB: u64 = 2048;

/// V8 flags that keep an Instance with a small Ceiling from outgrowing it under steady load.
///
/// workerd frees a request's native memory only when V8 collects the objects that hold it, and
/// V8 sizes its young generation and its first full collection for a far larger heap. The flags
/// shrink the young generation (a semi-space of a megabyte for every 128 MB of Ceiling, rounded
/// down to a power of two) and bring the first full collection forward (at four times that in
/// the old generation). Neither caps the heap, so an App that needs the memory still gets it.
pub(crate) fn heap_flags(ceiling_mb: u64) -> Vec<String> {
    if ceiling_mb >= HEAP_FLAGS_BELOW_MB {
        return Vec::new();
    }
    let semi_space_mb = 1u64 << (ceiling_mb / 128).max(1).ilog2();
    vec![
        format!("--max-semi-space-size={semi_space_mb}"),
        format!("--initial-old-space-size={}", semi_space_mb * 4),
    ]
}

/// The exact encoded Config and its content hash. Encoded bytes can contain secrets.
pub struct EncodedConfig {
    pub bytes: Vec<u8>,
    pub version: String,
    /// Registry map after applying the current class requests.
    pub class_keys: ClassKeys,
}

impl std::fmt::Debug for EncodedConfig {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("EncodedConfig")
            .field("version", &self.version)
            .finish_non_exhaustive()
    }
}

/// Encodes a deterministic fixture Config using the vendored workerd schema.
#[cfg(test)]
fn encode_app_config(input: &AppConfigInput<'_>) -> Result<EncodedConfig, String> {
    encode_app_config_with_runtime(
        input,
        &SocketBindings::default(),
        &ClusterSettings::default(),
    )
}

/// Encodes a fixture Config as a first Commit.
#[cfg(test)]
fn encode_app_config_with_runtime(
    input: &AppConfigInput<'_>,
    sockets: &SocketBindings,
    cluster: &ClusterSettings,
) -> Result<EncodedConfig, String> {
    let classes = preflight_class_update(input.workers, &ClassKeys::default())?;
    encode_preflighted_app_config(
        input,
        sockets,
        cluster,
        classes,
        &SecretBindings::new(),
        &BTreeMap::new(),
    )
}

/// Encodes a Config with preflighted active namespaces and Instance settings.
pub(crate) fn encode_preflighted_app_config(
    input: &AppConfigInput<'_>,
    sockets: &SocketBindings,
    cluster: &ClusterSettings,
    classes: ClassPlan,
    secrets: &SecretBindings,
    directives: &BTreeMap<&str, Directives>,
) -> Result<EncodedConfig, String> {
    if sockets.public_name.is_empty()
        || sockets.operator_name.is_empty()
        || sockets.public_name == sockets.operator_name
    {
        return Err("public and Operator socket names must be nonempty and distinct".into());
    }
    if cluster.bucket.is_empty() || cluster.key.len() < 32 {
        return Err(
            "Cluster bucket must be nonempty and key must contain at least 32 bytes".into(),
        );
    }
    for worker in input.workers {
        worker.artifact.validate()?;
        validate_worker_config(worker)?;
    }
    for script in secrets.keys() {
        if !input
            .workers
            .iter()
            .any(|worker| worker.script == script && worker.artifact.module.is_some())
        {
            return Err(format!(
                "secret bindings target {script:?}, which has no Worker module"
            ));
        }
    }
    let bytes = encode_config(
        input, &classes, sockets, cluster, secrets, directives, false,
    )?;
    let version = hex_digest(&encode_config(
        input, &classes, sockets, cluster, secrets, directives, true,
    )?);
    Ok(EncodedConfig {
        bytes,
        version,
        class_keys: classes.class_keys,
    })
}

/// Create the writable roots referenced by generated DiskDirectory services.
pub(crate) fn prepare_storage_dirs(root: &Path) -> std::io::Result<()> {
    for directory in ["durable-objects", "kv", "d1", "queues", "workflows", "cron"] {
        std::fs::create_dir_all(root.join(directory))?;
    }
    Ok(())
}

fn encode_config(
    input: &AppConfigInput<'_>,
    classes: &ClassPlan,
    sockets: &SocketBindings,
    cluster: &ClusterSettings,
    secrets: &SecretBindings,
    directives: &BTreeMap<&str, Directives>,
    redact_secrets: bool,
) -> Result<Vec<u8>, String> {
    let mut message = Builder::new(HeapAllocator::new());
    let mut config = message.init_root::<crate::workerd_capnp::config::Builder<'_>>();
    // The flags follow the Instance's Ceiling, which is no part of the App Config's Version.
    if !redact_secrets {
        let mut v8_flags = config
            .reborrow()
            .init_v8_flags(cluster.v8_flags.len() as u32);
        for (index, flag) in cluster.v8_flags.iter().enumerate() {
            v8_flags.set(index as u32, flag.as_str());
        }
    }
    let workers = input.workers;
    let bundle_plan = AppBundlePlan::build(workers)?;
    let worker_service_count = workers
        .iter()
        .filter(|worker| worker.artifact.module.is_some())
        .count();
    let console_api = cluster.console_api.filter(|_| worker_service_count != 0);
    // Where organismd listens is no part of the App Config's Version.
    let metrics = cluster
        .metrics
        .as_deref()
        .filter(|_| !redact_secrets && worker_service_count != 0);
    let asset_service_count = workers
        .iter()
        .filter(|worker| worker.artifact.config.contains_key("assets"))
        .count();
    let bundled_service_count = bundle_plan.service_count();
    let r2_service_count = r2::service_count(workers)?;
    let operator_bindings = (sockets.operator_service == operator::SERVICE)
        .then(|| operator::Bindings::collect(workers))
        .transpose()?;
    if sockets.public_service == operator::SERVICE {
        return Err("Operator infrastructure cannot be a public socket target".into());
    }
    if [&sockets.public_service, &sockets.operator_service]
        .iter()
        .any(|name| r2::private_service(name))
    {
        return Err("R2 infrastructure cannot be a socket target".into());
    }
    if [&sockets.public_service, &sockets.operator_service]
        .iter()
        .any(|name| *name == CONSOLE_API_SERVICE)
    {
        return Err("Console API infrastructure cannot be a socket target".into());
    }
    if [&sockets.public_service, &sockets.operator_service]
        .iter()
        .any(|name| *name == METRICS_SERVICE)
    {
        return Err("Metrics infrastructure cannot be a socket target".into());
    }
    let durable_object_storage_count = usize::from(workers.iter().any(|worker| {
        worker.artifact.module.is_some()
            && durable_object_bindings(worker.artifact).is_ok_and(|bindings| {
                bindings
                    .iter()
                    .any(|binding| binding.get("script_name").is_none())
            })
    }));
    let total_services = worker_service_count
        + asset_service_count
        + bundled_service_count
        + durable_object_storage_count
        + r2_service_count
        + usize::from(console_api.is_some())
        + usize::from(metrics.is_some())
        + usize::from(sockets.router.is_some())
        + sockets.addresses().len()
        + usize::from(operator_bindings.is_some())
        + usize::from(worker_service_count != 0);
    let mut config_services = config.reborrow().init_services(total_services as u32);
    let mut names = BTreeSet::new();
    for worker in workers {
        crate::app_config::validate_worker_service_name(worker.script)?;
        if worker.artifact.module.is_some() && !names.insert(worker.script.to_string()) {
            return Err(format!(
                "Worker service name {:?} is duplicated",
                worker.script
            ));
        }
        if worker.artifact.config.contains_key("assets") {
            let generated = asset_service_name(worker.script);
            if !names.insert(generated.clone()) {
                return Err(format!(
                    "generated assets service name {generated:?} collides with another service"
                ));
            }
        }
        validate_binding_names(worker.artifact, secrets.get(worker.script))?;
    }
    let asset_only: BTreeSet<&str> = workers
        .iter()
        .filter(|worker| {
            worker.artifact.module.is_none() && worker.artifact.config.contains_key("assets")
        })
        .map(|worker| worker.script)
        .collect();
    let mut worker_service_index = 0;
    for worker in workers {
        if worker.script.is_empty() {
            return Err("Worker service name must not be empty".into());
        }
        let module = &worker.artifact.module;
        if module.is_none() {
            continue;
        }
        let mut service = config_services.reborrow().get(worker_service_index as u32);
        worker_service_index += 1;
        service.set_name(worker.script);
        let mut target = service.init_worker();
        // workerd's default "internet" service allows only public addresses.
        // Landlock and the sandbox grants isolate Apps from each other and the
        // API, so App Workers may also reach private networks (the tailnet)
        // and loopback. Built-in Workers keep their own outbound.
        target
            .reborrow()
            .init_global_outbound()
            .set_name(NETWORK_SERVICE);
        if let Some(module) = module {
            let wasm = &worker.artifact.wasm;
            let mut modules = target.reborrow().init_modules((1 + wasm.len()) as u32);
            let mut main = modules.reborrow().get(0);
            main.set_name(&module.name);
            main.set_es_module(&module.content);
            for (index, wasm) in wasm.iter().enumerate() {
                let bytes = base64::Engine::decode(
                    &base64::engine::general_purpose::STANDARD,
                    &wasm.content,
                )
                .map_err(|error| format!("wasm {:?}: invalid base64: {error}", wasm.name))?;
                let mut item = modules.reborrow().get((index + 1) as u32);
                item.set_name(&wasm.name);
                item.set_wasm(&bytes);
            }
        }
        let config = &worker.artifact.config;
        let date = config
            .get("compatibility_date")
            .and_then(Value::as_str)
            .ok_or_else(|| format!("Worker {:?} needs config.compatibility_date", worker.script))?;
        target.set_compatibility_date(date);
        let flags = string_array(config.get("compatibility_flags"), "compatibility_flags")?;
        let mut compatibility_flags = target
            .reborrow()
            .init_compatibility_flags(flags.len() as u32);
        for (index, flag) in flags.iter().enumerate() {
            compatibility_flags.set(index as u32, flag);
        }
        let vars = object(config.get("vars"), "vars")?;
        let service_bindings = array(config.get("services"), "services")?;
        let worker_loaders = array(config.get("worker_loaders"), "worker_loaders")?;
        let durable_objects = durable_object_bindings(worker.artifact)?;
        let mut seen_classes = BTreeSet::new();
        let owned_objects = durable_objects
            .iter()
            .filter(|binding| binding.get("script_name").is_none())
            .filter_map(|binding| binding.get("class_name").and_then(Value::as_str))
            .filter(|class_name| seen_classes.insert(*class_name))
            .collect::<Vec<_>>();
        let asset_binding = asset_binding(worker.artifact)?;
        let kv_namespaces = array(config.get("kv_namespaces"), "kv_namespaces")?;
        let d1_databases = array(config.get("d1_databases"), "d1_databases")?;
        let queue_producers = array(
            config
                .get("queues")
                .and_then(|value| value.get("producers")),
            "queues.producers",
        )?;
        let workflows = array(config.get("workflows"), "workflows")?;
        let r2_buckets = r2::bindings(worker)?;
        let binding_count = vars.len()
            + service_bindings.len()
            + worker_loaders.len()
            + durable_objects.len()
            + usize::from(asset_binding.is_some())
            + kv_namespaces.len()
            + d1_databases.len()
            + queue_producers.len()
            + workflows.len()
            + r2_buckets.len()
            + usize::from(console_api.is_some())
            + secrets.get(worker.script).map_or(0, BTreeMap::len);
        let mut bindings = target.reborrow().init_bindings(binding_count as u32);
        for (index, (name, value)) in vars.iter().enumerate() {
            let mut binding = bindings.reborrow().get(index as u32);
            binding.set_name(name);
            if redact_secrets
                && input
                    .secret_vars
                    .contains(&(worker.script.to_string(), name.clone()))
            {
                binding.set_text("");
            } else {
                match value {
                    Value::String(value) => binding.set_text(value),
                    value => binding.set_json(value.to_string()),
                }
            }
        }
        for (index, durable_object) in durable_objects.iter().enumerate() {
            let name = durable_object
                .get("name")
                .and_then(Value::as_str)
                .ok_or_else(|| "durable_objects.bindings[].name must be a string".to_string())?;
            let class_name = durable_object
                .get("class_name")
                .and_then(Value::as_str)
                .ok_or_else(|| {
                    "durable_objects.bindings[].class_name must be a string".to_string()
                })?;
            let script = durable_object
                .get("script_name")
                .and_then(Value::as_str)
                .unwrap_or(worker.script);
            let id = ClassId::new(script, class_name);
            if !classes.assignments.contains_key(&id) {
                return Err(format!(
                    "no uniqueKey was resolved for {class_name:?} in Worker {script:?}"
                ));
            }
            let mut binding = bindings.reborrow().get(index as u32 + vars.len() as u32);
            binding.set_name(name);
            let mut namespace = binding.init_durable_object_namespace();
            namespace.set_class_name(class_name);
            if script != worker.script {
                namespace.set_service_name(script);
            }
        }
        let mut binding_index = vars.len() + durable_objects.len();
        for service_binding in service_bindings {
            let binding_name = service_binding
                .get("binding")
                .and_then(Value::as_str)
                .ok_or_else(|| "services[].binding must be a string".to_string())?;
            let service_name = service_binding
                .get("service")
                .and_then(Value::as_str)
                .ok_or_else(|| "services[].service must be a string".to_string())?;
            if service_name == operator::SERVICE {
                return Err(
                    "Operator infrastructure cannot be an App service binding target".into(),
                );
            }
            if r2::private_service(service_name) {
                return Err("R2 infrastructure cannot be an App service binding target".into());
            }
            if service_name.split('\0').next() == Some(METRICS_SERVICE) {
                return Err(
                    "Metrics infrastructure cannot be an App service binding target".into(),
                );
            }
            if service_name.split('\0').next() == Some(CONSOLE_API_SERVICE) {
                return Err(
                    "Console API infrastructure cannot be an App service binding target".into(),
                );
            }
            let mut binding = bindings.reborrow().get(binding_index as u32);
            binding.set_name(binding_name);
            let mut designator = binding.init_service();
            let entrypoint = service_binding.get("entrypoint").and_then(Value::as_str);
            // A module-less member has only the generated assets service.
            if asset_only.contains(service_name) {
                if entrypoint.is_some_and(|name| name != "default") {
                    return Err(format!(
                        "service binding {binding_name:?} cannot select a named entrypoint on asset-only Worker {service_name:?}"
                    ));
                }
                designator.set_name(asset_service_name(service_name));
            } else {
                designator.set_name(service_name);
                if let Some(entrypoint) = entrypoint {
                    designator.set_entrypoint(entrypoint);
                }
            }
            if let Some(props) = service_binding.get("props") {
                designator.init_props().set_json(props.to_string());
            }
            binding_index += 1;
        }
        for loader in worker_loaders {
            let binding_name = loader
                .get("binding")
                .and_then(Value::as_str)
                .ok_or_else(|| "worker_loaders[].binding must be a string".to_string())?;
            let mut binding = bindings.reborrow().get(binding_index as u32);
            binding.set_name(binding_name);
            binding.init_worker_loader();
            binding_index += 1;
        }
        if let Some(binding) = asset_binding {
            let asset_service_name = asset_service_name(worker.script);
            let mut binding_config = bindings.reborrow().get(binding_index as u32);
            binding_config.set_name(binding);
            let mut designator = binding_config.init_service();
            designator.set_name(&asset_service_name);
            designator.set_entrypoint("AssetWorker");
            binding_index += 1;
        }
        let r2_index = write_bundled_bindings(
            &mut bindings,
            binding_index,
            kv_namespaces,
            d1_databases,
            queue_producers,
            workflows,
        )?;
        for (index, bucket) in r2_buckets.iter().enumerate() {
            r2::write_binding(bindings.reborrow().get((r2_index + index) as u32), bucket)?;
        }
        if console_api.is_some() {
            let mut binding = bindings
                .reborrow()
                .get((r2_index + r2_buckets.len()) as u32);
            binding.set_name(CONSOLE_API_BINDING);
            binding.init_service().set_name(CONSOLE_API_SERVICE);
        }
        if let Some(secrets) = secrets.get(worker.script) {
            let start = binding_count - secrets.len();
            for (i, (name, value)) in secrets.iter().enumerate() {
                secret_bindings::write(
                    bindings.reborrow().get((start + i) as u32),
                    name,
                    value,
                    redact_secrets,
                )?;
            }
        }
        if !workflows.is_empty() {
            let definitions = bundle_plan
                .workflows
                .iter()
                .filter(|definition| definition.script == worker.script)
                .collect::<Vec<_>>();
            write_workflows_engine(&mut target, &definitions);
        }
        if !owned_objects.is_empty() {
            target
                .reborrow()
                .init_durable_object_storage()
                .set_local_disk(DO_STORAGE_SERVICE);
        }
        let mut namespaces = target
            .reborrow()
            .init_durable_object_namespaces(owned_objects.len() as u32);
        for (index, class_name) in owned_objects.into_iter().enumerate() {
            let id = ClassId::new(worker.script, class_name);
            let key = classes.assignments.get(&id).ok_or_else(|| {
                format!(
                    "no uniqueKey was resolved for {class_name:?} in {:?}",
                    worker.script
                )
            })?;
            let mut namespace = namespaces.reborrow().get(index as u32);
            namespace.set_class_name(class_name);
            namespace.set_unique_key(key);
            namespace.set_enable_sql(classes.sqlite.contains(&id));
        }
    }
    let mut asset_index = 0;
    for worker in workers {
        let Some(assets) = worker.artifact.config.get("assets") else {
            continue;
        };
        let service_name = asset_service_name(worker.script);
        let mut asset_service = config_services
            .reborrow()
            .get((worker_service_count + asset_index) as u32);
        asset_index += 1;
        asset_service.set_name(&service_name);
        let mut assets_config = asset_service.init_assets();
        let directory = assets
            .get("directory")
            .and_then(Value::as_str)
            .unwrap_or("assets");
        let path = if redact_secrets {
            PathBuf::from("<asset-root>")
                .join(worker.script)
                .join(directory)
        } else {
            input.assets_root.join(worker.script).join(directory)
        };
        assets_config.set_path(path.to_string_lossy());
        let mut config_json = Map::new();
        for key in [
            "html_handling",
            "not_found_handling",
            "base_path",
            "run_worker_first",
        ] {
            if let Some(value) = assets.get(key) {
                config_json.insert(key.to_string(), value.clone());
            }
        }
        if let Some(directives) = directives.get(worker.script) {
            for (directive, text) in directives {
                config_json.insert(directive.config_key().into(), Value::String(text.clone()));
            }
        }
        assets_config.set_config(Value::Object(config_json).to_string());
        if worker.artifact.module.is_some() {
            assets_config.init_user_worker().set_name(worker.script);
        } else {
            let date = worker
                .artifact
                .config
                .get("compatibility_date")
                .and_then(Value::as_str)
                .ok_or_else(|| {
                    format!("Worker {:?} needs config.compatibility_date", worker.script)
                })?;
            assets_config.set_compatibility_date(date);
            let flags = string_array(
                worker.artifact.config.get("compatibility_flags"),
                "compatibility_flags",
            )?;
            let mut asset_flags = assets_config.init_compatibility_flags(flags.len() as u32);
            for (index, flag) in flags.iter().enumerate() {
                asset_flags.set(index as u32, flag);
            }
        }
    }
    let bundled_index = worker_service_count + asset_service_count;
    write_app_bundled_services(
        &mut config_services,
        bundled_index,
        &bundle_plan,
        &cluster.storage_root,
        redact_secrets,
    )?;
    if durable_object_storage_count > 0 {
        let path = if redact_secrets {
            PathBuf::from("<storage-root>/durable-objects")
        } else {
            cluster.storage_root.join("durable-objects")
        };
        add_bundled_disk_service(
            &mut config_services,
            bundled_index + bundled_service_count,
            DO_STORAGE_SERVICE.into(),
            &path,
        );
    }
    if r2_service_count > 0 {
        r2::write_services(
            &mut config_services,
            bundled_index + bundled_service_count + durable_object_storage_count,
            cluster
                .r2_store
                .as_ref()
                .ok_or("R2 bindings require App storage settings")?,
            redact_secrets,
        )?;
    }
    let mut infrastructure_index =
        bundled_index + bundled_service_count + durable_object_storage_count + r2_service_count;
    if let Some(address) = console_api {
        let mut service = config_services.reborrow().get(infrastructure_index as u32);
        service.set_name(CONSOLE_API_SERVICE);
        let mut external = service.init_external();
        external.set_address(address.to_string());
        external.init_http();
        infrastructure_index += 1;
    }
    if let Some(socket) = metrics {
        let socket = socket
            .to_str()
            .ok_or("the metrics socket path is not UTF-8")?;
        let mut service = config_services.reborrow().get(infrastructure_index as u32);
        service.set_name(METRICS_SERVICE);
        let mut external = service.init_external();
        external.set_address(format!("unix:{socket}"));
        external.init_http();
        infrastructure_index += 1;
    }
    if let Some(router) = sockets.router {
        router.write(
            config_services.reborrow().get(infrastructure_index as u32),
            workers,
            metrics.is_some(),
        );
        infrastructure_index += 1;
        for script in &router.addresses {
            let service = config_services.reborrow().get(infrastructure_index as u32);
            router.write_address(service, script, workers, metrics.is_some())?;
            infrastructure_index += 1;
        }
    }
    if let Some(bindings) = operator_bindings {
        operator::write(
            config_services.reborrow().get(infrastructure_index as u32),
            bindings,
        );
        infrastructure_index += 1;
    }
    if worker_service_count != 0 {
        let mut service = config_services.reborrow().get(infrastructure_index as u32);
        service.set_name(NETWORK_SERVICE);
        match &cluster.outbound {
            Some(socket) => write_filter(service, socket, redact_secrets)?,
            None => write_network(service),
        }
    }
    if metrics.is_some() {
        write_tracing(&mut config);
    }
    write_sockets(&mut config, sockets, metrics.is_some());
    write_cluster(&mut config, cluster, redact_secrets);
    Ok(capnp::serialize::write_message_to_words(&message))
}

/// Sends every App Worker's outbound call to the App's Outbound filter. In
/// `proxy` style the request line carries the whole URL, the only place
/// workerd tells https from http: in `host` style both arrive alike.
fn write_filter(
    mut service: crate::workerd_capnp::service::Builder<'_>,
    socket: &Path,
    redact: bool,
) -> Result<(), String> {
    let mut message = Builder::new(HeapAllocator::new());
    let mut server = message.init_root::<crate::filter_capnp::filter_server::Builder<'_>>();
    // The path differs from one filter to the next, so the Version leaves it out.
    server.set_address(match redact {
        true => "unix:<outbound-filter>".to_string(),
        false => format!("unix:{}", socket.display()),
    });
    (server.reborrow().init_http()).set_style(crate::workerd_capnp::http_options::Style::Proxy);
    // Lets `connect()` start TLS inside the filter's tunnel. Only the patched
    // workerd (nix/workerd.nix) knows the option; another ignores it, and
    // such a `connect()` fails.
    (server.init_connect_tls_options()).set_trust_browser_cas(true);
    (message.get_root_as_reader())
        .and_then(|server| service.set_external(server))
        .map_err(|error| format!("encode the Outbound filter's server: {error}"))
}

/// Lets App Workers reach every network themselves but for link-local and
/// cloud metadata addresses.
fn write_network(service: crate::workerd_capnp::service::Builder<'_>) {
    let mut network = service.init_network();
    let mut allow = network.reborrow().init_allow(3);
    allow.set(0, "public");
    allow.set(1, "private");
    allow.set(2, "local");
    // "private" covers link-local and most cloud metadata addresses, so
    // deny them back out: 169.254.0.0/16 (so 169.254.169.254) and
    // fe80::/10, the IPv6 metadata servers of AWS (fd00:ec2::254), Google
    // (fd20:ce::254), Oracle (fd00:c1::a9fe:a9fe) and Scaleway
    // (fd00:42::42), all inside fc00::/7, and Alibaba's 100.100.100.200
    // (inside 100.64.0.0/10). Azure's platform endpoint, 168.63.129.16,
    // is a public address. A deny entry at least as specific as the allow
    // overrides it. workerd also matches an IPv4-mapped peer
    // (::ffff:169.254.169.254) against IPv4 ranges, so it needs no entry
    // of its own.
    let mut deny = network.reborrow().init_deny(8);
    deny.set(0, "169.254.0.0/16");
    deny.set(1, "fe80::/10");
    deny.set(2, "fd00:ec2::254/128");
    deny.set(3, "100.100.100.200/32");
    deny.set(4, "fd20:ce::254/128");
    deny.set(5, "168.63.129.16/32");
    deny.set(6, "fd00:c1::a9fe:a9fe/128");
    deny.set(7, "fd00:42::42/128");
    // workerd's implicit internet service trusts the browser CAs; an
    // explicit Network without TLS options can't make any https:// fetch.
    network.init_tls_options().set_trust_browser_cas(true);
}

fn asset_service_name(script: &str) -> String {
    format!("{script}-assets")
}

const DO_STORAGE_SERVICE: &str = "__organism-durable-object-storage";
const KV_SERVICE: &str = "__organism-kv";
const D1_SERVICE: &str = "__organism-d1";
const QUEUES_SERVICE: &str = "__organism-queues";
const WORKFLOWS_SERVICE: &str = "__organism-workflows";
const CRON_SERVICE: &str = "__organism-cron";

struct WorkflowDefinition<'a> {
    name: &'a str,
    script: &'a str,
    class_name: &'a str,
    settings: Value,
}

struct AppBundlePlan<'a> {
    has_kv: bool,
    has_d1: bool,
    has_queues: bool,
    queue_consumers: Vec<(&'a str, &'a Value)>,
    workflows: Vec<WorkflowDefinition<'a>>,
    crons: BTreeMap<String, Vec<String>>,
    preserve_non_retryable_workflows: bool,
}

impl<'a> AppBundlePlan<'a> {
    fn build(workers: &'a [WorkerInput<'a>]) -> Result<Self, String> {
        let mut plan = Self {
            has_kv: false,
            has_d1: false,
            has_queues: false,
            queue_consumers: Vec::new(),
            workflows: Vec::new(),
            crons: BTreeMap::new(),
            preserve_non_retryable_workflows: false,
        };
        let mut workflow_indexes = BTreeMap::<&str, usize>::new();
        let mut workflow_error_modes = BTreeSet::new();
        let mut consumer_queues = BTreeSet::new();
        for worker in workers {
            let config = &worker.artifact.config;
            plan.has_kv |= !array(config.get("kv_namespaces"), "kv_namespaces")?.is_empty();
            plan.has_d1 |= !array(config.get("d1_databases"), "d1_databases")?.is_empty();
            let queues = config.get("queues");
            let producers = array(
                queues.and_then(|value| value.get("producers")),
                "queues.producers",
            )?;
            let consumers = array(
                queues.and_then(|value| value.get("consumers")),
                "queues.consumers",
            )?;
            plan.has_queues |= !producers.is_empty() || !consumers.is_empty();
            for consumer in consumers {
                let queue = consumer
                    .get("queue")
                    .and_then(Value::as_str)
                    .ok_or_else(|| "queues.consumers[].queue must be a string".to_string())?;
                if !consumer_queues.insert(queue.to_string()) {
                    return Err(format!(
                        "queues: queue {queue:?} has more than one consumer in the App"
                    ));
                }
                plan.queue_consumers.push((worker.script, consumer));
            }
            let worker_workflows = array(config.get("workflows"), "workflows")?;
            if !worker_workflows.is_empty() {
                let date = config
                    .get("compatibility_date")
                    .and_then(Value::as_str)
                    .ok_or_else(|| {
                        format!("Worker {:?} needs config.compatibility_date", worker.script)
                    })?;
                let flags = string_array(config.get("compatibility_flags"), "compatibility_flags")?;
                workflow_error_modes.insert(
                    flags.contains(&"workflows_preserve_non_retryable_error_message")
                        || (date >= "2026-05-14"
                            && !flags.contains(&"workflows_replace_non_retryable_error_message")),
                );
            }
            for workflow in worker_workflows {
                if workflow
                    .get("script_name")
                    .is_some_and(|script| script.as_str() != Some(worker.script))
                {
                    return Err(
                        "workflows: script_name targeting another Worker is not supported".into(),
                    );
                }
                if workflow.get("schedules").is_some() {
                    return Err("workflows: schedules is not supported".into());
                }
                let name = workflow_name(workflow)?;
                let definition = WorkflowDefinition {
                    name,
                    script: worker.script,
                    class_name: workflow
                        .get("class_name")
                        .and_then(Value::as_str)
                        .ok_or_else(|| "workflows[].class_name must be a string".to_string())?,
                    settings: workflow_settings_entry(workflow),
                };
                if let Some(&index) = workflow_indexes.get(name) {
                    let prior = &plan.workflows[index];
                    if prior.script != definition.script {
                        return Err(format!(
                            "Workflow name {name:?} is declared more than once in the App, by Workers {:?} and {:?}",
                            prior.script, definition.script
                        ));
                    }
                    if prior.class_name != definition.class_name
                        || !same_workflow_settings(&prior.settings, &definition.settings)
                    {
                        return Err(format!(
                            "Workflow name {name:?} has conflicting definitions in Worker {:?}",
                            worker.script
                        ));
                    }
                } else {
                    workflow_indexes.insert(name, plan.workflows.len());
                    plan.workflows.push(definition);
                }
            }
            let crons = array(
                config.get("triggers").and_then(|value| value.get("crons")),
                "triggers.crons",
            )?;
            if !crons.is_empty() {
                if matches!(worker.script, "SCHEDULE" | "CRONS") {
                    return Err(format!(
                        "A Worker named {} cannot have triggers.crons.",
                        worker.script
                    ));
                }
                let entries = plan.crons.entry(worker.script.to_string()).or_default();
                for cron in crons {
                    entries.push(
                        cron.as_str()
                            .ok_or_else(|| "triggers.crons entries must be strings".to_string())?
                            .to_string(),
                    );
                }
            }
        }
        if workflow_error_modes.len() > 1 {
            return Err("workflows: Workers with Workflows must agree on NonRetryableError compatibility mode".into());
        }
        plan.preserve_non_retryable_workflows =
            workflow_error_modes.first().copied().unwrap_or(false);
        Ok(plan)
    }

    fn service_count(&self) -> usize {
        usize::from(self.has_kv) * 3
            + usize::from(self.has_d1) * 2
            + usize::from(self.has_queues) * 2
            + usize::from(!self.workflows.is_empty()) * 2
            + usize::from(!self.crons.is_empty()) * 2
    }
}

fn kv_identity(item: &Value) -> Result<(&str, &str), String> {
    let binding = item
        .get("binding")
        .and_then(Value::as_str)
        .ok_or_else(|| "kv_namespaces[].binding must be a string".to_string())?;
    Ok((
        binding,
        item.get("id").and_then(Value::as_str).unwrap_or(binding),
    ))
}

fn write_bundled_bindings(
    bindings: &mut capnp::struct_list::Builder<'_, crate::workerd_capnp::worker::binding::Owned>,
    mut at: usize,
    kv: &[Value],
    d1: &[Value],
    producers: &[Value],
    workflows: &[Value],
) -> Result<usize, String> {
    for item in kv {
        let (binding, id) = kv_identity(item)?;
        let mut target = bindings.reborrow().get(at as u32);
        target.set_name(binding);
        let mut designator = target.init_kv_namespace();
        designator.set_name(KV_SERVICE);
        designator
            .init_props()
            .set_json(serde_json::json!({"namespace":id}).to_string());
        at += 1;
    }
    for item in d1 {
        let binding = item
            .get("binding")
            .and_then(Value::as_str)
            .ok_or_else(|| "d1_databases[].binding must be a string".to_string())?;
        let database = item
            .get("preview_database_id")
            .and_then(Value::as_str)
            .or_else(|| item.get("database_id").and_then(Value::as_str))
            .unwrap_or(binding);
        let mut target = bindings.reborrow().get(at as u32);
        target.set_name(binding);
        let mut wrapper = target.init_wrapped();
        wrapper.set_module_name("cloudflare-internal:d1-api");
        let mut fetcher = wrapper.init_inner_bindings(1).get(0);
        fetcher.set_name("fetcher");
        let mut service = fetcher.init_service();
        service.set_name(D1_SERVICE);
        service
            .init_props()
            .set_json(serde_json::json!({"database":database}).to_string());
        at += 1;
    }
    for item in producers {
        let binding = item
            .get("binding")
            .and_then(Value::as_str)
            .ok_or_else(|| "queues.producers[].binding must be a string".to_string())?;
        let queue = item
            .get("queue")
            .and_then(Value::as_str)
            .ok_or_else(|| "queues.producers[].queue must be a string".to_string())?;
        let mut target = bindings.reborrow().get(at as u32);
        target.set_name(binding);
        let mut service = target.init_queue();
        service.set_name(QUEUES_SERVICE);
        service
            .init_props()
            .set_json(serde_json::json!({"queue":queue}).to_string());
        at += 1;
    }
    for item in workflows {
        let binding = item
            .get("binding")
            .and_then(Value::as_str)
            .ok_or_else(|| "workflows[].binding must be a string".to_string())?;
        let workflow = item
            .get("name")
            .and_then(Value::as_str)
            .ok_or_else(|| "workflows[].name must be a string".to_string())?;
        let mut target = bindings.reborrow().get(at as u32);
        target.set_name(binding);
        let mut wrapper = target.init_wrapped();
        wrapper.set_module_name("cloudflare-internal:workflows-api");
        let mut fetcher = wrapper.init_inner_bindings(1).get(0);
        fetcher.set_name("fetcher");
        workflow_binding(fetcher.init_service(), workflow);
        at += 1;
    }
    Ok(at)
}

fn workflow_binding(
    mut designator: crate::workerd_capnp::service_designator::Builder<'_>,
    workflow: &str,
) {
    designator.set_name(WORKFLOWS_SERVICE);
    designator.set_entrypoint("WorkflowBinding");
    designator
        .init_props()
        .set_json(serde_json::json!({"workflow":workflow}).to_string());
}

fn write_workflows_engine(
    worker: &mut crate::workerd_capnp::worker::Builder<'_>,
    workflows: &[&WorkflowDefinition<'_>],
) {
    let mut engine = worker.reborrow().init_workflows_engine();
    let mut actor = engine.reborrow().init_actor_class();
    actor.set_name(WORKFLOWS_SERVICE);
    actor.set_entrypoint("Engine");
    let mut entries = engine.init_workflows(workflows.len() as u32);
    for (index, definition) in workflows.iter().enumerate() {
        let mut entry = entries.reborrow().get(index as u32);
        entry.set_class_name(definition.class_name);
        entry.set_name(definition.name);
        workflow_binding(entry.init_binding_service(), definition.name);
    }
}

fn write_kv_service(
    services: &mut capnp::struct_list::Builder<'_, crate::workerd_capnp::service::Owned>,
    at: usize,
    storage_root: &Path,
    redact_secrets: bool,
) {
    let mut service = services.reborrow().get(at as u32);
    service.set_name(KV_SERVICE);
    let mut worker = service.init_worker();
    let mut modules = worker.reborrow().init_modules(1);
    let mut module = modules.reborrow().get(0);
    module.set_name("kv.js");
    module.set_bundled("/workerd/kv.js");
    worker.set_compatibility_date("2026-01-01");
    worker.reborrow().init_compatibility_flags(0);
    let storage_service = "__organism-kv-storage";
    worker
        .reborrow()
        .init_durable_object_storage()
        .set_local_disk(storage_service);
    let mut namespace = worker.reborrow().init_durable_object_namespaces(1).get(0);
    namespace.set_class_name("KVNamespace");
    namespace.set_unique_key(crate::app_config::BUNDLED_KV_KEY);
    namespace.set_enable_sql(true);
    let mut bindings = worker.reborrow().init_bindings(3);
    let mut shard = bindings.reborrow().get(0);
    shard.set_name("SHARD");
    shard
        .init_durable_object_namespace()
        .set_class_name("KVNamespace");
    let mut blobs = bindings.reborrow().get(1);
    blobs.set_name("BLOBS");
    blobs.init_service().set_name("__organism-kv-blobs");
    let mut clustered = bindings.get(2);
    clustered.set_name("CLUSTERED");
    clustered.set_json("true");

    let path = if redact_secrets {
        PathBuf::from("<storage-root>/kv")
    } else {
        storage_root.join("kv")
    };
    let mut disk = services.reborrow().get((at + 1) as u32);
    disk.set_name(storage_service);
    let mut disk_config = disk.init_disk();
    disk_config.set_path(path.to_string_lossy());
    disk_config.set_writable(true);

    let mut bucket = services.reborrow().get((at + 2) as u32);
    bucket.set_name("__organism-kv-blobs");
    bucket.init_bucket().set_path("kv/blobs");
}

fn write_app_bundled_services(
    services: &mut capnp::struct_list::Builder<'_, crate::workerd_capnp::service::Owned>,
    mut at: usize,
    plan: &AppBundlePlan<'_>,
    storage_root: &Path,
    redact_secrets: bool,
) -> Result<(), String> {
    if plan.has_kv {
        write_kv_service(services, at, storage_root, redact_secrets);
        at += 3;
    }
    if plan.has_d1 {
        add_bundled_worker_service(
            services,
            at,
            D1_SERVICE,
            "d1",
            Some("D1Database"),
            crate::app_config::BUNDLED_D1_KEY,
            1,
            false,
            |bindings| {
                let mut database = bindings.reborrow().get(0);
                database.set_name("DATABASE");
                database
                    .init_durable_object_namespace()
                    .set_class_name("D1Database");
                Ok(())
            },
        )?;
        set_bundled_disk(
            services,
            at + 1,
            "__organism-d1-storage",
            storage_root,
            "d1",
            redact_secrets,
        );
        at += 2;
    }
    if plan.has_queues {
        let consumer_workers = plan
            .queue_consumers
            .iter()
            .map(|(script, _)| *script)
            .collect::<BTreeSet<_>>();
        add_bundled_worker_service(
            services,
            at,
            QUEUES_SERVICE,
            "queues",
            Some("QueueShard"),
            crate::app_config::BUNDLED_QUEUES_KEY,
            2 + consumer_workers.len(),
            false,
            |bindings| {
                let mut shard = bindings.reborrow().get(0);
                shard.set_name("SHARD");
                shard
                    .init_durable_object_namespace()
                    .set_class_name("QueueShard");
                let consumers = queue_consumers_for_plan(&plan.queue_consumers)?;
                let mut consumer_binding = bindings.reborrow().get(1);
                consumer_binding.set_name("CONSUMERS");
                consumer_binding.set_json(consumers.to_string());
                for (index, script) in consumer_workers.iter().enumerate() {
                    let binding_name = queue_consumer_binding(script);
                    let mut binding = bindings.reborrow().get((index + 2) as u32);
                    binding.set_name(&binding_name);
                    binding.init_service().set_name(script);
                }
                Ok(())
            },
        )?;
        set_bundled_disk(
            services,
            at + 1,
            "__organism-queues-storage",
            storage_root,
            "queues",
            redact_secrets,
        );
        at += 2;
    }
    if !plan.workflows.is_empty() {
        add_bundled_worker_service(
            services,
            at,
            WORKFLOWS_SERVICE,
            "workflows",
            None,
            "",
            plan.workflows.len() + 1,
            plan.preserve_non_retryable_workflows,
            |bindings| {
                let mut settings = Map::new();
                for (index, workflow) in plan.workflows.iter().enumerate() {
                    let name = workflow.name;
                    let mut binding = bindings.reborrow().get(index as u32);
                    binding.set_name(format!("workflow:{name}"));
                    let mut namespace = binding.init_durable_object_namespace();
                    namespace.set_class_name(crate::app_config::workflow_unique_key(name));
                    namespace.set_service_name(workflow.script);
                    settings.insert(name.into(), workflow.settings.clone());
                }
                let mut definition = bindings.reborrow().get(plan.workflows.len() as u32);
                definition.set_name("WORKFLOWS");
                definition.set_json(Value::Object(settings).to_string());
                Ok(())
            },
        )?;
        set_bundled_disk(
            services,
            at + 1,
            "__organism-workflows-storage",
            storage_root,
            "workflows",
            redact_secrets,
        );
        at += 2;
    }
    if !plan.crons.is_empty() {
        let target_workers = plan.crons.keys().collect::<Vec<_>>();
        add_bundled_worker_service(
            services,
            at,
            CRON_SERVICE,
            "cron",
            Some("Schedule"),
            crate::app_config::BUNDLED_CRON_KEY,
            2 + target_workers.len(),
            false,
            |bindings| {
                let mut schedule = bindings.reborrow().get(0);
                schedule.set_name("SCHEDULE");
                schedule
                    .init_durable_object_namespace()
                    .set_class_name("Schedule");
                let mut crons = Map::new();
                for (script, schedules) in &plan.crons {
                    crons.insert(script.clone(), serde_json::to_value(schedules).unwrap());
                }
                let mut config = bindings.reborrow().get(1);
                config.set_name("CRONS");
                config.set_json(Value::Object(crons).to_string());
                for (index, script) in target_workers.iter().enumerate() {
                    let mut binding = bindings.reborrow().get((index + 2) as u32);
                    binding.set_name(script);
                    binding.init_service().set_name(script);
                }
                Ok(())
            },
        )?;
        set_bundled_disk(
            services,
            at + 1,
            "__organism-cron-storage",
            storage_root,
            "cron",
            redact_secrets,
        );
    }
    Ok(())
}

fn set_bundled_disk(
    services: &mut capnp::struct_list::Builder<'_, crate::workerd_capnp::service::Owned>,
    index: usize,
    name: &str,
    storage_root: &Path,
    relative: &str,
    redact_secrets: bool,
) {
    let path = if redact_secrets {
        PathBuf::from("<storage-root>").join(relative)
    } else {
        storage_root.join(relative)
    };
    add_bundled_disk_service(services, index, name.to_string(), &path);
}

fn queue_consumer_binding(script: &str) -> String {
    format!("consumer_{script}")
}

fn queue_consumers_for_plan(consumers: &[(&str, &Value)]) -> Result<Value, String> {
    let mut result = Map::new();
    for (script, consumer) in consumers {
        let queue = consumer
            .get("queue")
            .and_then(Value::as_str)
            .ok_or_else(|| "queues.consumers[].queue must be a string".to_string())?;
        let mut settings = match queue_consumers(std::slice::from_ref(consumer))? {
            Value::Object(mut map) => map.remove(queue).expect("consumer config entry exists"),
            _ => unreachable!(),
        };
        settings["consumer"] = queue_consumer_binding(script).into();
        result.insert(queue.to_string(), settings);
    }
    Ok(Value::Object(result))
}

#[allow(clippy::too_many_arguments)]
fn add_bundled_worker_service<F>(
    services: &mut capnp::struct_list::Builder<'_, crate::workerd_capnp::service::Owned>,
    index: usize,
    name: &str,
    module: &str,
    class: Option<&str>,
    key: &str,
    binding_count: usize,
    preserve_non_retryable_workflows: bool,
    configure: F,
) -> Result<(), String>
where
    F: FnOnce(
        &mut capnp::struct_list::Builder<'_, crate::workerd_capnp::worker::binding::Owned>,
    ) -> Result<(), String>,
{
    let mut service = services.reborrow().get(index as u32);
    service.set_name(name);
    let mut worker = service.init_worker();
    let mut modules = worker.reborrow().init_modules(1);
    let mut module_config = modules.reborrow().get(0);
    module_config.set_name(format!("{module}.js"));
    module_config.set_bundled(format!("/workerd/{module}.js"));
    worker.reborrow().set_compatibility_date("2026-01-01");
    let mut flags = Vec::new();
    if matches!(module, "queues" | "cron") {
        flags.push("service_binding_extra_handlers");
    }
    if module == "workflows" && preserve_non_retryable_workflows {
        flags.push("workflows_preserve_non_retryable_error_message");
    }
    let mut compatibility_flags = worker
        .reborrow()
        .init_compatibility_flags(flags.len() as u32);
    for (index, flag) in flags.iter().enumerate() {
        compatibility_flags.set(index as u32, flag);
    }
    let storage = format!("{name}-storage");
    worker
        .reborrow()
        .init_durable_object_storage()
        .set_local_disk(&storage);
    if let Some(class) = class {
        let mut namespace = worker.reborrow().init_durable_object_namespaces(1).get(0);
        namespace.set_class_name(class);
        namespace.set_unique_key(key);
        namespace.set_enable_sql(true);
    }
    let mut bindings = worker.init_bindings(binding_count as u32);
    configure(&mut bindings)
}

fn add_bundled_disk_service(
    services: &mut capnp::struct_list::Builder<'_, crate::workerd_capnp::service::Owned>,
    index: usize,
    name: String,
    path: &Path,
) {
    let mut service = services.reborrow().get(index as u32);
    service.set_name(name);
    let mut disk = service.init_disk();
    disk.set_path(path.to_string_lossy());
    disk.set_writable(true);
}

fn queue_consumers(consumers: &[Value]) -> Result<Value, String> {
    let mut result = Map::new();
    for consumer in consumers {
        let queue = consumer
            .get("queue")
            .and_then(Value::as_str)
            .ok_or_else(|| "queues.consumers[].queue must be a string".to_string())?;
        let mut settings =
            Map::from_iter([("consumer".to_string(), Value::String("worker".into()))]);
        for (source, target) in [
            ("max_batch_size", "maxBatchSize"),
            ("max_batch_timeout", "maxBatchTimeout"),
            ("max_retries", "maxRetries"),
            ("retry_delay", "retryDelay"),
            ("max_concurrency", "maxConcurrency"),
            ("dead_letter_queue", "deadLetterQueue"),
        ] {
            if let Some(value) = consumer.get(source) {
                settings.insert(target.into(), value.clone());
            }
        }
        if result
            .insert(queue.into(), Value::Object(settings))
            .is_some()
        {
            return Err(format!(
                "queues: queue {queue:?} has more than one consumer"
            ));
        }
    }
    Ok(Value::Object(result))
}

fn workflow_name(item: &Value) -> Result<&str, String> {
    let name = item
        .get("name")
        .and_then(Value::as_str)
        .ok_or_else(|| "workflows[].name must be a string".to_string())?;
    let mut chars = name.chars();
    if name.len() <= 64
        && chars
            .next()
            .is_some_and(|c| c.is_ascii_alphanumeric() || c == '_')
        && chars.all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-')
    {
        Ok(name)
    } else {
        Err(format!(
            "Workflow name {name:?} must be 1-64 ASCII letters, numbers, underscores, or hyphens, starting with a letter, number, or underscore"
        ))
    }
}

fn workflow_settings_entry(item: &Value) -> Value {
    let mut settings = Map::new();
    if let Some(steps) = item.pointer("/limits/steps") {
        settings.insert("steps".into(), steps.clone());
    }
    let mut retention = Map::new();
    for (field, key) in [
        ("success_retention", "success"),
        ("error_retention", "error"),
    ] {
        if let Some(value) = item
            .get("default_retention")
            .and_then(|value| value.get(field))
        {
            retention.insert(key.into(), value.clone());
        }
    }
    if !retention.is_empty() {
        settings.insert("retention".into(), Value::Object(retention));
    }
    Value::Object(settings)
}

fn same_workflow_settings(left: &Value, right: &Value) -> bool {
    // The defaults and duration units here match the pinned workflows.js.
    // Compare the effective values, but emit the first row's original settings.
    let equal = |path, default, parse: fn(&Value) -> Option<f64>| {
        let resolve = |value: &Value| match value.pointer(path) {
            None | Some(Value::Null) => Some(default),
            Some(value) => parse(value),
        };
        left.pointer(path) == right.pointer(path)
            || resolve(left).is_some_and(|value| Some(value) == resolve(right))
    };
    equal("/steps", 10_000.0, Value::as_f64)
        && ["/retention/success", "/retention/error"]
            .into_iter()
            .all(|path| equal(path, 30.0 * 86_400_000.0, workflow_duration_ms))
}

fn workflow_duration_ms(value: &Value) -> Option<f64> {
    if let Some(milliseconds) = value.as_f64() {
        return Some(milliseconds);
    }
    let whitespace = |c: char| (c.is_whitespace() && c != '\u{85}') || c == '\u{feff}';
    let text = value.as_str()?.trim_matches(whitespace);
    let end = text.find(|c: char| !(c.is_ascii_digit() || c == '.'))?;
    let (number, unit) = text.split_at(end);
    let (whole, fraction) = number.split_once('.').unwrap_or((number, "0"));
    if whole.is_empty() || fraction.is_empty() || !fraction.bytes().all(|c| c.is_ascii_digit()) {
        return None;
    }
    let unit = unit.trim_start_matches(whitespace);
    let factor = match unit.strip_suffix('s').unwrap_or(unit) {
        "millisecond" => 1.0,
        "second" => 1_000.0,
        "minute" => 60_000.0,
        "hour" => 3_600_000.0,
        "day" => 86_400_000.0,
        "week" => 7.0 * 86_400_000.0,
        "month" => 30.0 * 86_400_000.0,
        "year" => 365.0 * 86_400_000.0,
        _ => return None,
    };
    Some(number.parse::<f64>().ok()? * factor)
}

/// Has workerd export a span for every invocation to organismd, over the
/// private external service the App holds no binding to (ADR 0036).
fn write_tracing(config: &mut crate::workerd_capnp::config::Builder<'_>) {
    let mut tracing = config.reborrow().init_tracing();
    tracing.reborrow().init_otlp().set_name(METRICS_SERVICE);
    tracing.set_export_logs(false);
    tracing.set_batch_delay(METRICS_BATCH_DELAY_MS);
}

fn write_sockets(
    config: &mut crate::workerd_capnp::config::Builder<'_>,
    sockets: &SocketBindings,
    recorded: bool,
) {
    let mut list = config
        .reborrow()
        .init_sockets(2 + sockets.addresses().len() as u32);
    let mut public = list.reborrow().get(0);
    public.set_name(&sockets.public_name);
    public.reborrow().init_http();
    let mut service = public.init_service();
    service.set_name(&sockets.public_service);
    if recorded && sockets.router.is_some() && sockets.public_service == router::SERVICE {
        service.set_entrypoint(router::UNTRACED_ENTRYPOINT);
    }
    let mut operator = list.reborrow().get(1);
    operator.set_name(&sockets.operator_name);
    operator.reborrow().init_http();
    operator.init_service().set_name(&sockets.operator_service);
    for (index, script) in sockets.addresses().iter().enumerate() {
        let mut socket = list.reborrow().get(2 + index as u32);
        socket.set_name(address_socket(script));
        socket.reborrow().init_http();
        let mut service = socket.init_service();
        service.set_name(router::address_service(script));
        if recorded {
            service.set_entrypoint(router::UNTRACED_ENTRYPOINT);
        }
    }
}

fn write_cluster(
    config: &mut crate::workerd_capnp::config::Builder<'_>,
    settings: &ClusterSettings,
    redact_secrets: bool,
) {
    let mut cluster = config.reborrow().init_cluster();
    cluster.set_bucket(&settings.bucket);
    cluster.set_key(if redact_secrets {
        "organism-version-redacted-cluster-key-00000000"
    } else {
        &settings.key
    });
    cluster.set_stop_timeout_ms(2000);
    let mut options = settings.bucket_options.clone();
    options.sort();
    let mut list = cluster.init_bucket_options(options.len() as u32);
    for (index, option) in options.iter().enumerate() {
        let normalized;
        let option = if redact_secrets {
            match option.split_once('=') {
                Some((key, _))
                    if matches!(
                        key,
                        "aws_access_key_id"
                            | "aws_secret_access_key"
                            | "aws_token"
                            | "aws_credentials_file"
                            // organismd's own, on another port each time it starts.
                            | "aws_endpoint"
                    ) =>
                {
                    normalized = format!("{key}=<redacted>");
                    normalized.as_str()
                }
                _ => option,
            }
        } else {
            option
        };
        list.set(index as u32, option);
    }
}

fn hex_digest(bytes: &[u8]) -> String {
    let digest = Sha256::digest(bytes);
    digest.iter().map(|byte| format!("{byte:02x}")).collect()
}

fn object<'a>(value: Option<&'a Value>, field: &str) -> Result<&'a Map<String, Value>, String> {
    match value {
        None => Ok(empty_object()),
        Some(Value::Object(object)) => Ok(object),
        Some(_) => Err(format!("config.{field} must be an object")),
    }
}

fn empty_object() -> &'static Map<String, Value> {
    static EMPTY: std::sync::OnceLock<Map<String, Value>> = std::sync::OnceLock::new();
    EMPTY.get_or_init(Map::new)
}

fn validate_worker_config(worker: &WorkerInput<'_>) -> Result<(), String> {
    if worker.artifact.module.is_some() {
        return Ok(());
    }
    let config = &worker.artifact.config;
    for (field, used) in [
        (
            "vars",
            config
                .get("vars")
                .is_some_and(|value| value.as_object().is_some_and(|vars| !vars.is_empty())),
        ),
        (
            "durable_objects",
            config.get("durable_objects").is_some_and(|value| {
                value.get("bindings").is_some_and(|bindings| {
                    bindings
                        .as_array()
                        .is_some_and(|bindings| !bindings.is_empty())
                })
            }),
        ),
        (
            "kv_namespaces",
            config.get("kv_namespaces").is_some_and(|value| {
                value
                    .as_array()
                    .is_some_and(|bindings| !bindings.is_empty())
            }),
        ),
        (
            "triggers.crons",
            config
                .get("triggers")
                .and_then(|value| value.get("crons"))
                .is_some_and(|value| value.as_array().is_some_and(|crons| !crons.is_empty())),
        ),
        (
            "queues",
            config.get("queues").is_some_and(|value| {
                value.as_object().is_some_and(|queues| {
                    queues
                        .values()
                        .any(|value| value.as_array().is_some_and(|items| !items.is_empty()))
                })
            }),
        ),
        (
            "workflows",
            config
                .get("workflows")
                .is_some_and(|value| value.as_array().is_some_and(|items| !items.is_empty())),
        ),
        (
            "d1_databases",
            config
                .get("d1_databases")
                .is_some_and(|value| value.as_array().is_some_and(|items| !items.is_empty())),
        ),
    ] {
        if used {
            return Err(format!("{field} needs a Worker, but there is no main"));
        }
    }
    Ok(())
}

fn validate_binding_names(
    artifact: &Artifact,
    secrets: Option<&BTreeMap<String, SecretBinding>>,
) -> Result<(), String> {
    let mut names = BTreeSet::new();
    if let Some(secrets) = secrets {
        for name in secrets.keys() {
            if name.is_empty() || name.contains('\0') {
                return Err("a secret binding name must be nonempty and contain no NUL".into());
            }
            insert_unique_binding(&mut names, name)?;
        }
    }
    for name in object(artifact.config.get("vars"), "vars")?.keys() {
        insert_unique_binding(&mut names, name)?;
    }
    for binding in array(artifact.config.get("services"), "services")? {
        insert_binding_name(&mut names, binding, "services")?;
    }
    for binding in durable_object_bindings(artifact)? {
        let name = binding
            .get("name")
            .and_then(Value::as_str)
            .ok_or("config.durable_objects.bindings[].name must be a string")?;
        insert_unique_binding(&mut names, name)?;
    }
    for binding in array(artifact.config.get("worker_loaders"), "worker_loaders")? {
        insert_binding_name(&mut names, binding, "worker_loaders")?;
    }
    for binding in array(artifact.config.get("kv_namespaces"), "kv_namespaces")? {
        insert_binding_name(&mut names, binding, "kv_namespaces")?;
    }
    for binding in array(artifact.config.get("d1_databases"), "d1_databases")? {
        insert_binding_name(&mut names, binding, "d1_databases")?;
    }
    let queues = artifact.config.get("queues");
    for binding in array(
        queues.and_then(|value| value.get("producers")),
        "queues.producers",
    )? {
        insert_binding_name(&mut names, binding, "queues.producers")?;
    }
    for binding in array(artifact.config.get("workflows"), "workflows")? {
        insert_binding_name(&mut names, binding, "workflows")?;
    }
    for binding in array(artifact.config.get("r2_buckets"), "r2_buckets")? {
        insert_binding_name(&mut names, binding, "r2_buckets")?;
    }
    if let Some(name) = asset_binding(artifact)? {
        insert_unique_binding(&mut names, name)?;
    }
    Ok(())
}

fn asset_binding(artifact: &Artifact) -> Result<Option<&str>, String> {
    artifact
        .config
        .get("assets")
        .and_then(|assets| assets.get("binding"))
        .map(|binding| {
            binding
                .as_str()
                .ok_or_else(|| "assets.binding must be a string".to_string())
        })
        .transpose()
}

fn insert_binding_name<'a>(
    names: &mut BTreeSet<&'a str>,
    binding: &'a Value,
    field: &str,
) -> Result<(), String> {
    let name = binding
        .get("binding")
        .and_then(Value::as_str)
        .ok_or_else(|| format!("config.{field}[].binding must be a string"))?;
    insert_unique_binding(names, name)
}

fn insert_unique_binding<'a>(names: &mut BTreeSet<&'a str>, name: &'a str) -> Result<(), String> {
    if name.split('\0').next() == Some(CONSOLE_API_BINDING) {
        return Err(format!(
            "Worker binding name {name:?} is reserved for the Console API"
        ));
    }
    if !names.insert(name) {
        return Err(format!("Worker binding name {name:?} is duplicated"));
    }
    Ok(())
}

fn durable_object_bindings(artifact: &Artifact) -> Result<&[Value], String> {
    match artifact
        .config
        .get("durable_objects")
        .and_then(|value| value.get("bindings"))
    {
        None => Ok(&[]),
        Some(Value::Array(bindings)) => Ok(bindings),
        Some(_) => Err("config.durable_objects.bindings must be an array".into()),
    }
}

fn array<'a>(value: Option<&'a Value>, field: &str) -> Result<&'a [Value], String> {
    match value {
        None => Ok(&[]),
        Some(Value::Array(values)) => Ok(values),
        Some(_) => Err(format!("config.{field} must be an array")),
    }
}

fn string_array<'a>(value: Option<&'a Value>, field: &str) -> Result<Vec<&'a str>, String> {
    array(value, field)?
        .iter()
        .map(|value| {
            value
                .as_str()
                .ok_or_else(|| format!("config.{field} entries must be strings"))
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use capnp::message::ReaderOptions;
    use serde_json::json;

    fn artifact() -> Artifact {
        serde_json::from_value(json!({
            "module": {"name":"index.js", "content":"export default {};"},
            "wasm": [{"name":"lib/add.wasm", "content":"AGFzbQ=="}],
            "config": {"compatibility_date":"2026-01-01", "compatibility_flags":["nodejs_compat"], "vars":{"A":"one","JSON":{"n":1},"SELF_URL":"https://shop.example"}, "worker_loaders":[{"binding":"LOADER"}],
                "services":[{"binding":"API","service":"api","entrypoint":"fetch","props":{"tenant":"x"}}]}
        })).unwrap()
    }

    #[test]
    fn emits_parseable_deterministic_capnp_and_hashes_encoded_version() {
        let worker = WorkerInput {
            script: "shop",
            artifact: &artifact(),
        };
        let input = AppConfigInput {
            workers: std::slice::from_ref(&worker),
            assets_root: Path::new("/assets"),
            secret_vars: &BTreeSet::new(),
        };
        let one = encode_app_config(&input).unwrap();
        let two = encode_app_config(&input).unwrap();
        assert_eq!(one.bytes, two.bytes);
        assert_eq!(one.version.len(), 64);
        let reader =
            capnp::serialize::read_message(one.bytes.as_slice(), ReaderOptions::new()).unwrap();
        let config = reader
            .get_root::<crate::workerd_capnp::config::Reader<'_>>()
            .unwrap();
        let services = config.get_services().unwrap();
        assert_eq!(
            services.len(),
            2,
            "the Worker and the shared network service"
        );
        let worker = match services.get(0).which().unwrap() {
            crate::workerd_capnp::service::Which::Worker(worker) => worker.unwrap(),
            _ => panic!("expected Worker service"),
        };
        let modules = match worker.which().unwrap() {
            crate::workerd_capnp::worker::Which::Modules(modules) => modules.unwrap(),
            _ => panic!("expected ES modules"),
        };
        assert_eq!(modules.len(), 2);
        let main = match modules.get(0).which().unwrap() {
            crate::workerd_capnp::worker::module::Which::EsModule(source) => source.unwrap(),
            _ => panic!("expected ES module source"),
        };
        assert_eq!(main, "export default {};");
        let wasm = match modules.get(1).which().unwrap() {
            crate::workerd_capnp::worker::module::Which::Wasm(bytes) => bytes.unwrap(),
            _ => panic!("expected wasm module bytes"),
        };
        assert_eq!(wasm.to_vec(), b"\0asm");
        let bindings = worker.get_bindings().unwrap();
        let self_url = match bindings.get(2).which().unwrap() {
            crate::workerd_capnp::worker::binding::Which::Text(value) => value.unwrap(),
            _ => panic!("expected self_url variable"),
        };
        assert_eq!(self_url, "https://shop.example");
        let service = match bindings.get(3).which().unwrap() {
            crate::workerd_capnp::worker::binding::Which::Service(service) => service.unwrap(),
            _ => panic!("expected service binding"),
        };
        assert_eq!(service.get_name().unwrap(), "api");
        let props = match service.get_props().which().unwrap() {
            crate::workerd_capnp::service_designator::props::Which::Json(json) => json.unwrap(),
            _ => panic!("expected JSON service props"),
        };
        assert_eq!(
            serde_json::from_str::<Value>(props.to_str().unwrap()).unwrap(),
            json!({"tenant":"x"})
        );
        assert!(matches!(
            bindings.get(4).which().unwrap(),
            crate::workerd_capnp::worker::binding::Which::WorkerLoader(_)
        ));
    }

    #[test]
    fn app_workers_reach_public_private_and_local_networks() {
        let worker = WorkerInput {
            script: "shop",
            artifact: &artifact(),
        };
        let input = AppConfigInput {
            workers: std::slice::from_ref(&worker),
            assets_root: Path::new("/assets"),
            secret_vars: &BTreeSet::new(),
        };
        let encoded = encode_app_config(&input).unwrap();
        let reader =
            capnp::serialize::read_message(encoded.bytes.as_slice(), ReaderOptions::new()).unwrap();
        let config = reader
            .get_root::<crate::workerd_capnp::config::Reader<'_>>()
            .unwrap();
        let services = config.get_services().unwrap();
        let mut network = None;
        let mut outbound = None;
        for service in services.iter() {
            match service.which().unwrap() {
                crate::workerd_capnp::service::Which::Network(allowed) => {
                    network = Some((
                        service.get_name().unwrap().to_string().unwrap(),
                        allowed.unwrap(),
                    ));
                }
                crate::workerd_capnp::service::Which::Worker(worker)
                    if service.get_name().unwrap() == "shop" =>
                {
                    outbound = Some(
                        worker
                            .unwrap()
                            .get_global_outbound()
                            .unwrap()
                            .get_name()
                            .unwrap()
                            .to_string()
                            .unwrap(),
                    );
                }
                _ => {}
            }
        }
        let (name, network) = network.expect("a network service for App Workers");
        let allow = network
            .get_allow()
            .unwrap()
            .iter()
            .map(|entry| entry.unwrap().to_string().unwrap())
            .collect::<Vec<_>>();
        assert_eq!(allow, ["public", "private", "local"]);
        // Link-local and cloud metadata addresses (169.254.169.254, the IPv6
        // metadata servers of AWS, Google, Oracle and Scaleway, Alibaba's
        // 100.100.100.200 and Azure's 168.63.129.16) are always denied; a
        // deny entry overrides the allow.
        let deny = network
            .get_deny()
            .unwrap()
            .iter()
            .map(|entry| entry.unwrap().to_string().unwrap())
            .collect::<Vec<_>>();
        assert_eq!(
            deny,
            [
                "169.254.0.0/16",
                "fe80::/10",
                "fd00:ec2::254/128",
                "100.100.100.200/32",
                "fd20:ce::254/128",
                "168.63.129.16/32",
                "fd00:c1::a9fe:a9fe/128",
                "fd00:42::42/128"
            ]
        );
        // An explicit Network without TLS options has no TLS client at all,
        // so every https:// global fetch would fail.
        assert!(network.has_tls_options());
        assert!(network.get_tls_options().unwrap().get_trust_browser_cas());
        assert_eq!(outbound.as_deref(), Some(name.as_str()));
    }

    #[test]
    fn app_workers_call_out_through_the_apps_filter() {
        let worker = WorkerInput {
            script: "shop",
            artifact: &artifact(),
        };
        let input = AppConfigInput {
            workers: std::slice::from_ref(&worker),
            assets_root: Path::new("/assets"),
            secret_vars: &BTreeSet::new(),
        };
        let encode = |outbound: Option<&str>| {
            let cluster = ClusterSettings {
                outbound: outbound.map(PathBuf::from),
                ..ClusterSettings::default()
            };
            encode_app_config_with_runtime(&input, &SocketBindings::default(), &cluster).unwrap()
        };
        let encoded = encode(Some("/run/out-1/s"));
        let reader =
            capnp::serialize::read_message(encoded.bytes.as_slice(), ReaderOptions::new()).unwrap();
        let config = reader
            .get_root::<crate::workerd_capnp::config::Reader<'_>>()
            .unwrap();
        let services = config.get_services().unwrap();
        let network = (services.iter())
            .find(|service| service.get_name().unwrap() == NETWORK_SERVICE)
            .unwrap();
        let external = match network.which().unwrap() {
            crate::workerd_capnp::service::Which::External(external) => external.unwrap(),
            _ => panic!("expected an external service"),
        };
        assert_eq!(external.get_address().unwrap(), "unix:/run/out-1/s");
        let http = match external.which().unwrap() {
            crate::workerd_capnp::external_server::Which::Http(http) => http.unwrap(),
            _ => panic!("expected HTTP"),
        };
        // Only there does a request say whether it is http or https.
        assert_eq!(
            http.get_style().unwrap(),
            crate::workerd_capnp::http_options::Style::Proxy
        );
        // The option of our patch is one pointer past the released struct.
        let pointers = capnp::raw::get_struct_pointer_section(external);
        assert_eq!(pointers.len(), 5);
        let tls = (pointers.get(4))
            .get_as::<crate::workerd_capnp::tls_options::Reader<'_>>()
            .unwrap();
        assert!(tls.get_trust_browser_cas());

        assert_eq!(encoded.version, encode(Some("/run/out-2/s")).version);
        assert_ne!(encoded.version, encode(None).version);
    }

    #[test]
    fn app_workers_share_one_bundled_kv_service_and_namespace() {
        let mut first = artifact();
        first.config.insert(
            "kv_namespaces".into(),
            json!([{"binding":"CACHE","id":"cache-id"}]),
        );
        let mut second = artifact();
        second.config.insert(
            "kv_namespaces".into(),
            json!([{"binding":"OTHER_CACHE","id":"other-id"}]),
        );
        let workers = [
            WorkerInput {
                script: "shop",
                artifact: &first,
            },
            WorkerInput {
                script: "api",
                artifact: &second,
            },
        ];
        let encoded = encode_app_config_with_runtime(
            &AppConfigInput {
                workers: &workers,
                assets_root: Path::new("/assets"),
                secret_vars: &BTreeSet::new(),
            },
            &SocketBindings::default(),
            &ClusterSettings::default(),
        )
        .unwrap();
        let reader =
            capnp::serialize::read_message(encoded.bytes.as_slice(), ReaderOptions::new()).unwrap();
        let config = reader
            .get_root::<crate::workerd_capnp::config::Reader<'_>>()
            .unwrap();
        let services = config.get_services().unwrap();
        assert_eq!(
            services.len(),
            6,
            "two Workers share one KV service, storage disk, and BLOBS bucket"
        );
        let kv = match services.get(2).which().unwrap() {
            crate::workerd_capnp::service::Which::Worker(worker) => worker.unwrap(),
            _ => panic!("expected the single bundled KV Worker"),
        };
        assert_eq!(kv.get_durable_object_namespaces().unwrap().len(), 1);
        for (index, binding_name) in [(0, "CACHE"), (1, "OTHER_CACHE")] {
            let service = match services.get(index).which().unwrap() {
                crate::workerd_capnp::service::Which::Worker(worker) => worker.unwrap(),
                _ => panic!("expected user Worker"),
            };
            let bindings = service.get_bindings().unwrap();
            let binding = bindings
                .iter()
                .find(|binding| binding.get_name().unwrap() == binding_name)
                .unwrap();
            let namespace = match binding.which().unwrap() {
                crate::workerd_capnp::worker::binding::Which::KvNamespace(namespace) => {
                    namespace.unwrap()
                }
                _ => panic!("expected KV namespace binding"),
            };
            assert_eq!(namespace.get_name().unwrap(), "__organism-kv");
        }
    }

    #[test]
    fn bundled_services_are_app_wide_and_workflow_engines_are_initialized() {
        use crate::workerd_capnp::worker::binding;

        let mut first = artifact();
        first.config.insert(
            "d1_databases".into(),
            json!([{"binding":"DB_ONE","database_name":"db-one"}]),
        );
        first.config.insert("queues".into(), json!({"producers":[{"binding":"QUEUE_ONE","queue":"q1"}],"consumers":[{"queue":"q1","max_batch_size":8}]}));
        first.config.insert(
            "workflows".into(),
            json!([
                {"binding":"FLOW_ONE","name":"flow-one","class_name":"FlowOne","limits":{"steps":10}},
                {"binding":"FLOW_ALIAS","name":"flow-one","class_name":"FlowOne","script_name":"shop","limits":{"steps":10.0},"default_retention":{}},
                {"binding":"FLOW_DEFAULT","name":"flow-default","class_name":"FlowDefault","default_retention":{"error_retention":30000}},
                {"binding":"FLOW_DEFAULT_ALIAS","name":"flow-default","class_name":"FlowDefault","limits":{"steps":10000},"default_retention":{"error_retention":"30 seconds","success_retention":"1 month"}}
            ]),
        );
        first.config.insert(
            "compatibility_flags".into(),
            json!(["workflows_preserve_non_retryable_error_message"]),
        );
        first
            .config
            .insert("triggers".into(), json!({"crons":["*/5 * * * *"]}));
        let mut second = artifact();
        second.config.insert(
            "d1_databases".into(),
            json!([{"binding":"DB_TWO","database_name":"db-two"}]),
        );
        second.config.insert(
            "queues".into(),
            json!({"consumers":[{"queue":"q2","max_batch_size":4}]}),
        );
        second.config.insert(
            "workflows".into(),
            json!([{"binding":"FLOW_TWO","name":"flow-two","class_name":"FlowTwo"}]),
        );
        second.config.insert(
            "compatibility_flags".into(),
            json!(["workflows_preserve_non_retryable_error_message"]),
        );
        second
            .config
            .insert("triggers".into(), json!({"crons":["0 * * * *"]}));
        let workers = [
            WorkerInput {
                script: "shop",
                artifact: &first,
            },
            WorkerInput {
                script: "api",
                artifact: &second,
            },
        ];
        let encoded = encode_app_config(&AppConfigInput {
            workers: &workers,
            assets_root: Path::new("/assets"),
            secret_vars: &BTreeSet::new(),
        })
        .unwrap();
        let reader =
            capnp::serialize::read_message(encoded.bytes.as_slice(), ReaderOptions::new()).unwrap();
        let config = reader
            .get_root::<crate::workerd_capnp::config::Reader<'_>>()
            .unwrap();
        let services = config.get_services().unwrap();
        let names = services
            .iter()
            .map(|service| service.get_name().unwrap().to_string().unwrap())
            .collect::<Vec<_>>();
        for name in [D1_SERVICE, QUEUES_SERVICE, WORKFLOWS_SERVICE, CRON_SERVICE] {
            assert_eq!(
                names
                    .iter()
                    .filter(|candidate| candidate.as_str() == name)
                    .count(),
                1,
                "{name}: {names:?}"
            );
        }
        let worker = match services.get(0).which().unwrap() {
            crate::workerd_capnp::service::Which::Worker(worker) => worker.unwrap(),
            _ => panic!("expected App Worker"),
        };
        let d1_binding = worker
            .get_bindings()
            .unwrap()
            .iter()
            .find(|binding| binding.get_name().unwrap() == "DB_ONE")
            .unwrap();
        let wrapped = match d1_binding.which().unwrap() {
            crate::workerd_capnp::worker::binding::Which::Wrapped(wrapped) => wrapped.unwrap(),
            _ => panic!("expected wrapped D1 binding"),
        };
        let fetcher = wrapped.get_inner_bindings().unwrap().get(0);
        let service = match fetcher.which().unwrap() {
            crate::workerd_capnp::worker::binding::Which::Service(service) => service.unwrap(),
            _ => panic!("expected D1 service binding"),
        };
        let props = match service.get_props().which().unwrap() {
            crate::workerd_capnp::service_designator::props::Which::Json(json) => json.unwrap(),
            _ => panic!("expected JSON D1 props"),
        };
        assert_eq!(
            serde_json::from_str::<Value>(props.to_str().unwrap()).unwrap(),
            json!({"database":"DB_ONE"}),
            "Wrangler's local D1 fallback uses the binding when no ID is provided"
        );
        for alias in ["FLOW_ONE", "FLOW_ALIAS"] {
            let binding = worker
                .get_bindings()
                .unwrap()
                .iter()
                .find(|binding| binding.get_name().unwrap() == alias)
                .unwrap();
            assert!(matches!(
                binding.which().unwrap(),
                binding::Which::Wrapped(_)
            ));
        }
        let engine = worker.get_workflows_engine().unwrap();
        assert_eq!(engine.get_workflows().unwrap().len(), 2);
        assert_eq!(
            engine.get_actor_class().unwrap().get_name().unwrap(),
            WORKFLOWS_SERVICE
        );
        let cron = services
            .iter()
            .find(|service| service.get_name().unwrap().to_string().unwrap() == CRON_SERVICE)
            .unwrap();
        let cron_worker = match cron.which().unwrap() {
            crate::workerd_capnp::service::Which::Worker(worker) => worker.unwrap(),
            _ => panic!("expected bundled Cron Worker"),
        };
        assert!(
            cron_worker
                .get_compatibility_flags()
                .unwrap()
                .iter()
                .any(|flag| flag.unwrap().to_str().unwrap() == "service_binding_extra_handlers")
        );
        let bundles = [
            (D1_SERVICE, "D1Database"),
            (QUEUES_SERVICE, "QueueShard"),
            (CRON_SERVICE, "Schedule"),
        ];
        for (service_name, class_name) in bundles {
            let service = services
                .iter()
                .find(|service| service.get_name().unwrap().to_string().unwrap() == service_name)
                .unwrap();
            let worker = match service.which().unwrap() {
                crate::workerd_capnp::service::Which::Worker(worker) => worker.unwrap(),
                _ => panic!("expected bundled service Worker"),
            };
            let binding = worker.get_bindings().unwrap().get(0);
            let namespace = match binding.which().unwrap() {
                crate::workerd_capnp::worker::binding::Which::DurableObjectNamespace(namespace) => {
                    namespace.unwrap()
                }
                _ => panic!("{service_name} DO binding is not initialized"),
            };
            assert_eq!(namespace.get_class_name().unwrap(), class_name);
        }
        let workflows = services
            .iter()
            .find(|service| service.get_name().unwrap().to_string().unwrap() == WORKFLOWS_SERVICE)
            .unwrap();
        let workflows = match workflows.which().unwrap() {
            crate::workerd_capnp::service::Which::Worker(worker) => worker.unwrap(),
            _ => panic!("expected bundled Workflows Worker"),
        };
        let bindings = workflows.get_bindings().unwrap();
        assert_eq!(bindings.len(), 4);
        let namespace = bindings
            .iter()
            .find(|binding| binding.get_name().unwrap() == "workflow:flow-one")
            .unwrap();
        let binding::Which::DurableObjectNamespace(namespace) = namespace.which().unwrap() else {
            panic!("expected the native Workflow namespace");
        };
        let namespace = namespace.unwrap();
        assert_eq!(
            namespace.get_class_name().unwrap(),
            "miniflare-workflows-flow-one"
        );
        assert_eq!(namespace.get_service_name().unwrap(), "shop");
        let binding::Which::Json(settings) = bindings.get(3).which().unwrap() else {
            panic!("expected native Workflow settings");
        };
        assert_eq!(
            serde_json::from_str::<Value>(settings.unwrap().to_str().unwrap()).unwrap(),
            json!({"flow-one":{"steps":10},"flow-default":{"retention":{"error":30000}},"flow-two":{}})
        );
        assert!(
            workflows
                .get_compatibility_flags()
                .unwrap()
                .iter()
                .any(|flag| {
                    flag.unwrap().to_str().unwrap()
                        == "workflows_preserve_non_retryable_error_message"
                })
        );
    }

    #[test]
    fn durable_objects_use_writable_cluster_disk_storage() {
        let mut worker_artifact = artifact();
        worker_artifact.config.insert(
            "durable_objects".into(),
            json!({"bindings":[{"name":"COUNTER","class_name":"Counter"}]}),
        );
        let worker = WorkerInput {
            script: "shop",
            artifact: &worker_artifact,
        };
        let encoded = encode_app_config_with_runtime(
            &AppConfigInput {
                workers: std::slice::from_ref(&worker),
                assets_root: Path::new("/assets"),
                secret_vars: &BTreeSet::new(),
            },
            &SocketBindings::default(),
            &ClusterSettings {
                storage_root: PathBuf::from("/instance/apps/shop"),
                ..ClusterSettings::default()
            },
        )
        .unwrap();
        let reader =
            capnp::serialize::read_message(encoded.bytes.as_slice(), ReaderOptions::new()).unwrap();
        let config = reader
            .get_root::<crate::workerd_capnp::config::Reader<'_>>()
            .unwrap();
        let services = config.get_services().unwrap();
        let user = match services.get(0).which().unwrap() {
            crate::workerd_capnp::service::Which::Worker(worker) => worker.unwrap(),
            _ => panic!("expected Worker service"),
        };
        let storage = match user.get_durable_object_storage().which().unwrap() {
            crate::workerd_capnp::worker::durable_object_storage::Which::LocalDisk(service) => {
                service.unwrap()
            }
            _ => panic!("expected Cluster-backed localDisk storage"),
        };
        assert_eq!(storage, DO_STORAGE_SERVICE);
        let disk = services
            .iter()
            .find(|service| service.get_name().unwrap().to_string().unwrap() == DO_STORAGE_SERVICE)
            .unwrap();
        let disk = match disk.which().unwrap() {
            crate::workerd_capnp::service::Which::Disk(disk) => disk.unwrap(),
            _ => panic!("expected DO storage DiskDirectory"),
        };
        assert_eq!(
            disk.get_path().unwrap(),
            "/instance/apps/shop/durable-objects"
        );
        assert!(disk.get_writable());
        assert!(
            config.get_cluster().is_ok(),
            "Config must retain cluster storage authority"
        );
    }

    #[test]
    fn generated_disk_paths_do_not_change_version() {
        let mut artifact = artifact();
        artifact.config.insert(
            "d1_databases".into(),
            json!([{"binding":"DB","database_name":"db"}]),
        );
        let workers = [WorkerInput {
            script: "shop",
            artifact: &artifact,
        }];
        let input = AppConfigInput {
            workers: &workers,
            assets_root: Path::new("/assets"),
            secret_vars: &BTreeSet::new(),
        };
        let first = ClusterSettings {
            storage_root: PathBuf::from("/tmp/instance-one"),
            ..ClusterSettings::default()
        };
        let second = ClusterSettings {
            storage_root: PathBuf::from("/tmp/instance-two"),
            ..ClusterSettings::default()
        };
        let one =
            encode_app_config_with_runtime(&input, &SocketBindings::default(), &first).unwrap();
        let two =
            encode_app_config_with_runtime(&input, &SocketBindings::default(), &second).unwrap();
        assert_ne!(one.bytes, two.bytes);
        assert_eq!(one.version, two.version);
    }

    #[test]
    fn a_small_ceiling_shrinks_the_young_generation() {
        let flags = |semi: u64, old: u64| {
            vec![
                format!("--max-semi-space-size={semi}"),
                format!("--initial-old-space-size={old}"),
            ]
        };
        assert_eq!(heap_flags(1), flags(1, 4));
        assert_eq!(heap_flags(128), flags(1, 4));
        assert_eq!(heap_flags(255), flags(1, 4));
        assert_eq!(heap_flags(256), flags(2, 8));
        assert_eq!(heap_flags(300), flags(2, 8));
        assert_eq!(heap_flags(512), flags(4, 16));
        assert_eq!(heap_flags(1024), flags(8, 32));
        assert_eq!(heap_flags(2047), flags(8, 32));
        assert!(heap_flags(2048).is_empty());
        assert!(heap_flags(u64::MAX).is_empty());
    }

    #[test]
    fn v8_flags_reach_the_config_without_changing_version() {
        let artifact = artifact();
        let workers = [WorkerInput {
            script: "shop",
            artifact: &artifact,
        }];
        let input = AppConfigInput {
            workers: &workers,
            assets_root: Path::new("/assets"),
            secret_vars: &BTreeSet::new(),
        };
        let small = ClusterSettings {
            v8_flags: vec![
                "--max-semi-space-size=2".into(),
                "--initial-old-space-size=8".into(),
            ],
            ..ClusterSettings::default()
        };
        let plain = encode_app_config(&input).unwrap();
        let flagged =
            encode_app_config_with_runtime(&input, &SocketBindings::default(), &small).unwrap();
        let read = |bytes: &[u8]| {
            let message = capnp::serialize::read_message(bytes, ReaderOptions::new()).unwrap();
            let config = message
                .get_root::<crate::workerd_capnp::config::Reader<'_>>()
                .unwrap();
            config
                .get_v8_flags()
                .unwrap()
                .iter()
                .map(|flag| flag.unwrap().to_string().unwrap())
                .collect::<Vec<_>>()
        };
        assert_eq!(read(&plain.bytes), Vec::<String>::new());
        assert_eq!(
            read(&flagged.bytes),
            ["--max-semi-space-size=2", "--initial-old-space-size=8"]
        );
        assert_eq!(plain.version, flagged.version);
    }

    #[test]
    fn span_export_reaches_the_config_without_changing_version() {
        let artifact = artifact();
        let workers = [WorkerInput {
            script: "shop",
            artifact: &artifact,
        }];
        let input = AppConfigInput {
            workers: &workers,
            assets_root: Path::new("/assets"),
            secret_vars: &BTreeSet::new(),
        };
        let plan = router::RouterPlan {
            app: "shop",
            default_script: "shop",
            services: BTreeMap::new(),
            hostnames: BTreeMap::new(),
            policies: BTreeMap::from([("shop", None)]),
            max_request_body_bytes: 1024,
            addresses: vec!["shop"],
        };
        let sockets = SocketBindings {
            public_service: router::SERVICE.into(),
            router: Some(&plan),
            ..SocketBindings::default()
        };
        let recorded = ClusterSettings {
            metrics: Some("/tmp/organism-otlp-x/otlp.sock".into()),
            ..ClusterSettings::default()
        };
        let encode = |cluster: &ClusterSettings| {
            encode_app_config_with_runtime(&input, &sockets, cluster).unwrap()
        };
        // Whether the Config exports spans, the public socket's entrypoint,
        // the router's module and the export's address.
        let read = |bytes: &[u8]| {
            let message = capnp::serialize::read_message(bytes, ReaderOptions::new()).unwrap();
            let config = message
                .get_root::<crate::workerd_capnp::config::Reader<'_>>()
                .unwrap();
            let public = config.get_sockets().unwrap().get(0);
            let crate::workerd_capnp::socket::Which::Http(_) = public.which().unwrap() else {
                panic!("the public socket is HTTP");
            };
            let entrypoint = public.get_service().unwrap().get_entrypoint().unwrap();
            // The listener of the Worker's own address enters as the public one.
            let own = config.get_sockets().unwrap().get(2);
            assert_eq!(own.get_name().unwrap(), "address-shop");
            let own = own.get_service().unwrap();
            assert_eq!(own.get_name().unwrap(), "__organism-address-shop");
            assert_eq!(own.get_entrypoint().unwrap(), entrypoint);
            let (mut module, mut address) = (String::new(), None);
            for service in config.get_services().unwrap() {
                let name = service.get_name().unwrap().to_str().unwrap();
                match service.which().unwrap() {
                    crate::workerd_capnp::service::Which::Worker(worker)
                        if name == router::SERVICE =>
                    {
                        let crate::workerd_capnp::worker::Which::Modules(modules) =
                            worker.unwrap().which().unwrap()
                        else {
                            panic!("the router has modules");
                        };
                        let crate::workerd_capnp::worker::module::Which::EsModule(text) =
                            modules.unwrap().get(0).which().unwrap()
                        else {
                            panic!("the router is an ES module");
                        };
                        module = text.unwrap().to_string().unwrap();
                    }
                    crate::workerd_capnp::service::Which::External(external)
                        if name == METRICS_SERVICE =>
                    {
                        let external = external.unwrap();
                        address = Some(external.get_address().unwrap().to_string().unwrap());
                    }
                    _ => {}
                }
            }
            let tracing = config.has_tracing().then(|| {
                let tracing = config.get_tracing().unwrap();
                let otlp = tracing.get_otlp().unwrap().get_name().unwrap();
                assert_eq!(otlp.to_str().unwrap(), METRICS_SERVICE);
                assert!(!tracing.get_export_logs());
                assert_eq!(tracing.get_batch_delay(), 100);
                assert_eq!(tracing.get_sample_ratio(), 1.0);
            });
            (
                tracing.is_some(),
                entrypoint.to_string().unwrap(),
                module,
                address,
            )
        };

        let plain = encode(&ClusterSettings::default());
        let traced = encode(&recorded);
        assert_eq!(plain.version, traced.version);
        let (tracing, entrypoint, module, address) = read(&plain.bytes);
        assert_eq!((tracing, entrypoint.as_str(), address), (false, "", None));
        assert!(!module.contains("as test"));
        let (tracing, entrypoint, module, address) = read(&traced.bytes);
        assert_eq!((tracing, entrypoint.as_str()), (true, "test"));
        assert_eq!(
            address.as_deref(),
            Some("unix:/tmp/organism-otlp-x/otlp.sock")
        );
        assert!(module.ends_with("\nexport { default as test } from \"router.js\";\n"));
    }

    #[test]
    fn the_span_receiver_is_no_target_of_an_app() {
        for target in [METRICS_SERVICE, "__organism-metrics\u{0}x"] {
            let mut artifact = artifact();
            artifact.config.insert(
                "services".into(),
                json!([{"binding": "SPANS", "service": target}]),
            );
            let workers = [WorkerInput {
                script: "shop",
                artifact: &artifact,
            }];
            let error = encode_app_config(&AppConfigInput {
                workers: &workers,
                assets_root: Path::new("/assets"),
                secret_vars: &BTreeSet::new(),
            })
            .expect_err("refused");
            assert!(error.contains("Metrics infrastructure"), "{error}");
        }
        let artifact = artifact();
        let workers = [WorkerInput {
            script: "shop",
            artifact: &artifact,
        }];
        let input = AppConfigInput {
            workers: &workers,
            assets_root: Path::new("/assets"),
            secret_vars: &BTreeSet::new(),
        };
        let sockets = SocketBindings {
            public_service: METRICS_SERVICE.into(),
            ..SocketBindings::default()
        };
        let error = encode_app_config_with_runtime(&input, &sockets, &ClusterSettings::default())
            .expect_err("refused");
        assert!(error.contains("Metrics infrastructure"), "{error}");
    }

    #[test]
    fn refuses_workflow_names_duplicated_across_app_workers() {
        let mut first = artifact();
        first.config.insert(
            "workflows".into(),
            json!([{"binding":"ORDERS","name":"orders","class_name":"OrderFlow"}]),
        );
        let mut second = artifact();
        second.config.insert(
            "workflows".into(),
            json!([{"binding":"ORDERS_V2","name":"orders","class_name":"OrderFlow"}]),
        );
        let workers = [
            WorkerInput {
                script: "shop",
                artifact: &first,
            },
            WorkerInput {
                script: "api",
                artifact: &second,
            },
        ];
        let error = encode_app_config(&AppConfigInput {
            workers: &workers,
            assets_root: Path::new("/assets"),
            secret_vars: &BTreeSet::new(),
        })
        .unwrap_err();
        assert!(
            error.contains("Workflow name") && error.contains("declared more than once"),
            "{error}"
        );
    }

    #[test]
    fn refuses_conflicting_workflow_aliases_in_one_worker() {
        let first = json!({"binding":"ORDERS","name":"orders","class_name":"OrderFlow"});
        for (key, value) in [
            ("class_name", json!("AnotherFlow")),
            ("limits", json!({"steps":10})),
            ("default_retention", json!({"error_retention":30})),
        ] {
            let mut alias = first.clone();
            alias["binding"] = json!("ORDERS_ALIAS");
            alias[key] = value;
            let mut worker = artifact();
            worker
                .config
                .insert("workflows".into(), json!([first, alias]));
            let workers = [WorkerInput {
                script: "shop",
                artifact: &worker,
            }];
            let error = encode_app_config(&AppConfigInput {
                workers: &workers,
                assets_root: Path::new("/assets"),
                secret_vars: &BTreeSet::new(),
            })
            .unwrap_err();
            assert!(
                error.contains("Workflow name \"orders\"") && error.contains("conflicting"),
                "{error}"
            );
        }
    }

    #[test]
    fn native_secret_bindings_keep_their_types_and_exclude_values_from_version() {
        use crate::workerd_capnp::worker::binding;

        let mut artifact = artifact();
        artifact.config.remove("services");
        let workers = [WorkerInput {
            script: "shop",
            artifact: &artifact,
        }];
        let input = AppConfigInput {
            workers: &workers,
            assets_root: Path::new("/assets"),
            secret_vars: &BTreeSet::new(),
        };
        let encode = |value, key| {
            let secrets = serde_json::from_value(json!({"shop": {
                "TOKEN": {"type": "secret_text", "text": value},
                "SETTINGS": {"type": "json", "json": {"token": value}},
                "KEY": {"type": "secret_key", "keyBase64": key,
                    "algorithm": {"name": "HMAC", "hash": "SHA-256"}, "usages": ["sign"]},
            }}))
            .unwrap();
            encode_preflighted_app_config(
                &input,
                &SocketBindings::default(),
                &ClusterSettings::default(),
                preflight_class_update(&workers, &ClassKeys::default()).unwrap(),
                &secrets,
                &BTreeMap::new(),
            )
            .unwrap()
        };
        let one = encode("synthetic-one", "YWJj");
        let two = encode("synthetic-two", "ZGVm");
        assert!(one.bytes != two.bytes);
        assert_eq!(one.version, two.version);
        let reader =
            capnp::serialize::read_message(one.bytes.as_slice(), ReaderOptions::new()).unwrap();
        let root = reader
            .get_root::<crate::workerd_capnp::config::Reader<'_>>()
            .unwrap();
        let crate::workerd_capnp::service::Worker(worker) =
            root.get_services().unwrap().get(0).which().unwrap()
        else {
            panic!("expected a Worker");
        };
        let bindings = worker.unwrap().get_bindings().unwrap();
        let get = |name| {
            bindings
                .iter()
                .find(|b| b.get_name().unwrap().to_str().unwrap() == name)
                .unwrap()
        };
        assert!(
            matches!(get("TOKEN").which().unwrap(), binding::Text(Ok(value)) if value.to_str().unwrap() == "synthetic-one")
        );
        assert!(
            matches!(get("SETTINGS").which().unwrap(), binding::Json(Ok(value)) if value.to_str().unwrap() == r#"{"token":"synthetic-one"}"#)
        );
        assert!(matches!(
            get("KEY").which().unwrap(),
            binding::CryptoKey(Ok(_))
        ));
    }

    #[test]
    fn secret_values_change_encoded_config_but_not_version() {
        let mut first = artifact();
        first
            .config
            .insert("vars".into(), json!({"TOKEN":"one","PUBLIC":"stable"}));
        let mut second = first.clone();
        second
            .config
            .insert("vars".into(), json!({"TOKEN":"two","PUBLIC":"stable"}));
        let public = first.clone();
        let workers_one = [
            WorkerInput {
                script: "shop",
                artifact: &first,
            },
            WorkerInput {
                script: "other",
                artifact: &public,
            },
        ];
        let workers_two = [
            WorkerInput {
                script: "shop",
                artifact: &second,
            },
            WorkerInput {
                script: "other",
                artifact: &public,
            },
        ];
        let secret_vars = BTreeSet::from([("shop".to_string(), "TOKEN".to_string())]);
        let one = encode_app_config(&AppConfigInput {
            workers: &workers_one,
            assets_root: Path::new("/assets"),
            secret_vars: &secret_vars,
        })
        .unwrap();
        let two = encode_app_config(&AppConfigInput {
            workers: &workers_two,
            assets_root: Path::new("/assets"),
            secret_vars: &secret_vars,
        })
        .unwrap();
        assert_ne!(one.bytes, two.bytes);
        assert_eq!(one.version, two.version);

        let mut public_changed = public.clone();
        public_changed
            .config
            .insert("vars".into(), json!({"TOKEN":"public-changed"}));
        let workers_three = [
            WorkerInput {
                script: "shop",
                artifact: &second,
            },
            WorkerInput {
                script: "other",
                artifact: &public_changed,
            },
        ];
        let three = encode_app_config(&AppConfigInput {
            workers: &workers_three,
            assets_root: Path::new("/assets"),
            secret_vars: &secret_vars,
        })
        .unwrap();
        assert_ne!(two.version, three.version);
    }

    #[test]
    fn kv_large_values_use_a_cluster_bucket_blob_service() {
        let mut artifact = artifact();
        artifact.config.insert(
            "kv_namespaces".into(),
            json!([
                {"binding":"CACHE", "id":"cache-id"},
                {"binding":"SECOND"}
            ]),
        );
        let worker = WorkerInput {
            script: "shop",
            artifact: &artifact,
        };
        let input = AppConfigInput {
            workers: &[worker],
            assets_root: Path::new("/assets"),
            secret_vars: &BTreeSet::new(),
        };
        let cluster = ClusterSettings {
            storage_root: PathBuf::from("/instance-a/apps/shop"),
            ..ClusterSettings::default()
        };
        let sockets = SocketBindings::default();
        let encoded = encode_app_config_with_runtime(&input, &sockets, &cluster).unwrap();
        let different_storage = ClusterSettings {
            storage_root: PathBuf::from("/instance-b/apps/shop"),
            ..cluster
        };
        let relocated =
            encode_app_config_with_runtime(&input, &sockets, &different_storage).unwrap();
        assert_ne!(encoded.bytes, relocated.bytes);
        assert_eq!(encoded.version, relocated.version);

        let reader =
            capnp::serialize::read_message(encoded.bytes.as_slice(), ReaderOptions::new()).unwrap();
        let config = reader
            .get_root::<crate::workerd_capnp::config::Reader<'_>>()
            .unwrap();
        let services = config.get_services().unwrap();
        let kv = match services.get(1).which().unwrap() {
            crate::workerd_capnp::service::Which::Worker(worker) => worker.unwrap(),
            _ => panic!("expected bundled KV Worker"),
        };
        let namespaces = kv.get_durable_object_namespaces().unwrap();
        assert_eq!(namespaces.len(), 1);
        assert_eq!(namespaces.get(0).get_class_name().unwrap(), "KVNamespace");
        let key = match namespaces.get(0).which().unwrap() {
            crate::workerd_capnp::worker::durable_object_namespace::Which::UniqueKey(key) => {
                key.unwrap()
            }
            _ => panic!("expected a uniqueKey Durable Object namespace"),
        };
        assert_eq!(key, crate::app_config::BUNDLED_KV_KEY);
        let bindings = kv.get_bindings().unwrap();
        let blobs = match bindings.get(1).which().unwrap() {
            crate::workerd_capnp::worker::binding::Which::Service(service) => service.unwrap(),
            _ => panic!("expected KV BLOBS service binding"),
        };
        assert_eq!(blobs.get_name().unwrap(), "__organism-kv-blobs");
        let blob_store = match services.get(3).which().unwrap() {
            crate::workerd_capnp::service::Which::Bucket(bucket) => bucket.unwrap(),
            _ => panic!("large KV values need a ClusterBucket blob service"),
        };
        assert_eq!(blob_store.get_path().unwrap(), "kv/blobs");
        let disk = match services.get(2).which().unwrap() {
            crate::workerd_capnp::service::Which::Disk(disk) => disk.unwrap(),
            _ => panic!("expected KV storage disk"),
        };
        assert!(disk.get_writable());
        assert_eq!(disk.get_path().unwrap(), "/instance-a/apps/shop/kv");
    }

    #[test]
    fn runtime_cluster_secrets_change_bytes_but_not_version() {
        let artifact = artifact();
        let worker = WorkerInput {
            script: "shop",
            artifact: &artifact,
        };
        let input = AppConfigInput {
            workers: &[worker],
            assets_root: Path::new("/assets"),
            secret_vars: &BTreeSet::new(),
        };
        let sockets = SocketBindings::default();
        let one_cluster = ClusterSettings {
            storage_root: PathBuf::from("/instance/apps/shop"),
            bucket: "s3://bucket/shop".into(),
            bucket_options: vec![
                "aws_credentials_file=/var/run/one".into(),
                "aws_endpoint=http://127.0.0.1:40001".into(),
                "aws_region=auto".into(),
            ],
            key: "first-secret-cluster-key-long-enough".into(),
            r2_store: None,
            console_api: None,
            metrics: None,
            v8_flags: Vec::new(),
            outbound: None,
        };
        let two_cluster = ClusterSettings {
            storage_root: PathBuf::from("/another-instance/apps/shop"),
            bucket: "s3://bucket/shop".into(),
            bucket_options: vec![
                "aws_region=auto".into(),
                "aws_credentials_file=/var/run/two".into(),
                "aws_endpoint=http://127.0.0.1:40002".into(),
            ],
            key: "second-secret-cluster-key-long-enough".into(),
            r2_store: None,
            console_api: None,
            metrics: None,
            v8_flags: Vec::new(),
            outbound: None,
        };
        let one = encode_app_config_with_runtime(&input, &sockets, &one_cluster).unwrap();
        let two = encode_app_config_with_runtime(&input, &sockets, &two_cluster).unwrap();
        assert_ne!(one.bytes, two.bytes);
        assert_eq!(one.version, two.version);
    }

    #[test]
    fn emits_registry_resolved_sqlite_namespace_and_binding() {
        let mut artifact = artifact();
        artifact.config.insert(
            "migrations".into(),
            json!([{"tag":"class:Counter","new_sqlite_classes":["Counter"]}]),
        );
        artifact.config.insert(
            "durable_objects".into(),
            json!({"bindings":[{"name":"COUNTER","class_name":"Counter"}]}),
        );
        let worker = WorkerInput {
            script: "shop",
            artifact: &artifact,
        };
        let class_id = ClassId::new("shop", "Counter");
        let input = AppConfigInput {
            workers: &[worker],
            assets_root: Path::new("/assets"),
            secret_vars: &BTreeSet::new(),
        };
        let encoded = encode_app_config(&input).unwrap();
        let expected = crate::app_config::derive_unique_key(&class_id);
        assert_eq!(encoded.class_keys.0.values().next().unwrap(), &expected);
        let reader =
            capnp::serialize::read_message(encoded.bytes.as_slice(), ReaderOptions::new()).unwrap();
        let config = reader
            .get_root::<crate::workerd_capnp::config::Reader<'_>>()
            .unwrap();
        let service = config.get_services().unwrap().get(0);
        let worker = match service.which().unwrap() {
            crate::workerd_capnp::service::Which::Worker(worker) => worker.unwrap(),
            _ => panic!("expected Worker"),
        };
        let namespaces = worker.get_durable_object_namespaces().unwrap();
        assert_eq!(namespaces.len(), 1);
        assert_eq!(namespaces.get(0).get_class_name().unwrap(), "Counter");
        assert!(namespaces.get(0).get_enable_sql());
        let actual = match namespaces.get(0).which().unwrap() {
            crate::workerd_capnp::worker::durable_object_namespace::Which::UniqueKey(key) => {
                key.unwrap()
            }
            _ => panic!("expected uniqueKey"),
        };
        assert_eq!(actual, expected);
    }

    #[test]
    fn encodes_asset_only_worker_with_http_socket_route() {
        let artifact: Artifact = serde_json::from_value(json!({
            "config": {
                "compatibility_date":"2026-01-01",
                "compatibility_flags":["nodejs_compat"],
                "assets":{"html_handling":"auto-trailing-slash"}
            },
            "assets": []
        }))
        .unwrap();
        let worker = WorkerInput {
            script: "site",
            artifact: &artifact,
        };
        let input = AppConfigInput {
            workers: &[worker],
            assets_root: Path::new("/assets"),
            secret_vars: &BTreeSet::new(),
        };
        let sockets = SocketBindings {
            public_name: "public".into(),
            public_service: "site-assets".into(),
            operator_name: "operator".into(),
            operator_service: "site-assets".into(),
            router: None,
        };
        let encoded =
            encode_app_config_with_runtime(&input, &sockets, &ClusterSettings::default()).unwrap();
        let different_root_input = AppConfigInput {
            workers: input.workers,
            assets_root: Path::new("/different/assets/root"),
            secret_vars: input.secret_vars,
        };
        let different_root = encode_app_config_with_runtime(
            &different_root_input,
            &sockets,
            &ClusterSettings::default(),
        )
        .unwrap();
        assert_ne!(encoded.bytes, different_root.bytes);
        assert_eq!(encoded.version, different_root.version);
        let reader =
            capnp::serialize::read_message(encoded.bytes.as_slice(), ReaderOptions::new()).unwrap();
        let config = reader
            .get_root::<crate::workerd_capnp::config::Reader<'_>>()
            .unwrap();
        let services = config.get_services().unwrap();
        assert_eq!(services.len(), 1);
        assert_eq!(services.get(0).get_name().unwrap(), "site-assets");
        let sockets = config.get_sockets().unwrap();
        let public = sockets.get(0);
        assert_eq!(public.get_name().unwrap(), "public");
        assert_eq!(
            public.get_service().unwrap().get_name().unwrap(),
            "site-assets"
        );
        let assets = match services.get(0).which().unwrap() {
            crate::workerd_capnp::service::Which::Assets(assets) => assets.unwrap(),
            _ => panic!("expected assets service"),
        };
        assert_eq!(assets.get_path().unwrap(), "/assets/site/assets");
        assert_eq!(assets.get_compatibility_date().unwrap(), "2026-01-01");
        assert!(
            assets
                .get_compatibility_flags()
                .unwrap()
                .iter()
                .any(|flag| flag.unwrap() == "nodejs_compat")
        );
    }

    #[test]
    fn refuses_named_entrypoint_on_asset_only_service_target() {
        let mut caller = artifact();
        caller.config.insert(
            "services".into(),
            json!([{"binding": "SITE", "service": "site", "entrypoint": "Named"}]),
        );
        let site: Artifact = serde_json::from_value(json!({
            "config": {"compatibility_date":"2026-01-01", "assets":{}},
            "assets": []
        }))
        .unwrap();
        let input = AppConfigInput {
            workers: &[
                WorkerInput {
                    script: "caller",
                    artifact: &caller,
                },
                WorkerInput {
                    script: "site",
                    artifact: &site,
                },
            ],
            assets_root: Path::new("/assets"),
            secret_vars: &BTreeSet::new(),
        };
        let Err(error) = encode_app_config(&input) else {
            panic!("named entrypoint on an asset-only target accepted");
        };
        assert!(error.contains("cannot select a named entrypoint on asset-only Worker"));
    }

    #[test]
    fn refuses_generated_assets_service_name_collisions() {
        let mut with_assets = artifact();
        with_assets
            .config
            .insert("assets".into(), json!({"binding":"ASSETS"}));
        let other = artifact();
        let workers = [
            WorkerInput {
                script: "shop",
                artifact: &with_assets,
            },
            WorkerInput {
                script: "shop-assets",
                artifact: &other,
            },
        ];
        let input = AppConfigInput {
            workers: &workers,
            assets_root: Path::new("/assets"),
            secret_vars: &BTreeSet::new(),
        };
        let error = encode_app_config(&input).unwrap_err();
        assert!(error.contains("service name"), "{error}");
    }

    #[test]
    fn refuses_duplicate_binding_names_across_binding_kinds() {
        let mut duplicate_services = artifact();
        duplicate_services.config.insert(
            "services".into(),
            json!([
                {"binding":"API", "service":"api"},
                {"binding":"API", "service":"other"}
            ]),
        );
        let worker = WorkerInput {
            script: "shop",
            artifact: &duplicate_services,
        };
        let input = AppConfigInput {
            workers: &[worker],
            assets_root: Path::new("/assets"),
            secret_vars: &BTreeSet::new(),
        };
        let error = encode_app_config(&input).unwrap_err();
        assert!(
            error.contains("binding name") && error.contains("duplicated"),
            "{error}"
        );

        let mut collision = artifact();
        collision
            .config
            .insert("vars".into(), json!({"API":"value"}));
        let worker = WorkerInput {
            script: "shop",
            artifact: &collision,
        };
        let input = AppConfigInput {
            workers: &[worker],
            assets_root: Path::new("/assets"),
            secret_vars: &BTreeSet::new(),
        };
        assert!(
            encode_app_config(&input)
                .unwrap_err()
                .contains("binding name")
        );
    }

    #[test]
    fn refuses_artifact_claims_on_the_private_console_api() {
        for (field, value) in [
            ("vars", json!({"__ORGANISM_CONSOLE_API": "mine"})),
            ("vars", json!({"__ORGANISM_CONSOLE_API\u{0}suffix": "mine"})),
            (
                "services",
                json!([{"binding": "API", "service": "__organism-console-api"}]),
            ),
            (
                "durable_objects",
                json!({"bindings": [{
                    "name": "__ORGANISM_CONSOLE_API", "binding": "OTHER", "class_name": "Cart",
                }]}),
            ),
        ] {
            let mut artifact = artifact();
            artifact.config.insert(field.into(), value);
            let input = AppConfigInput {
                workers: &[WorkerInput {
                    script: "shop",
                    artifact: &artifact,
                }],
                assets_root: Path::new("/assets"),
                secret_vars: &BTreeSet::new(),
            };
            let error = encode_app_config(&input).unwrap_err();
            assert!(error.contains("Console API"), "{field}: {error}");
        }
    }

    #[test]
    fn refuses_reserved_and_duplicate_worker_service_names() {
        let artifact = artifact();
        for scripts in [["shop", "shop"], ["__organism-router", "api"]] {
            let workers = scripts.map(|script| WorkerInput {
                script,
                artifact: &artifact,
            });
            let input = AppConfigInput {
                workers: &workers,
                assets_root: Path::new("/assets"),
                secret_vars: &BTreeSet::new(),
            };
            assert!(encode_app_config(&input).is_err());
        }
    }

    #[test]
    fn rejects_bundled_bindings_on_asset_only_workers() {
        let artifact: Artifact = serde_json::from_value(json!({
            "config": {
                "compatibility_date":"2026-01-01",
                "kv_namespaces":[{"binding":"CACHE","id":"cache"}],
                "assets":{"binding":"ASSETS"}
            },
            "assets": []
        }))
        .unwrap();
        let worker = WorkerInput {
            script: "site",
            artifact: &artifact,
        };
        let error = encode_app_config(&AppConfigInput {
            workers: &[worker],
            assets_root: Path::new("/assets"),
            secret_vars: &BTreeSet::new(),
        })
        .unwrap_err();
        assert!(error.contains("kv_namespaces needs a Worker"), "{error}");
    }

    #[test]
    fn rejects_duplicate_names_for_bundled_worker_bindings() {
        let mut artifact = artifact();
        artifact
            .config
            .insert("vars".into(), json!({"CACHE":"value"}));
        artifact.config.insert(
            "kv_namespaces".into(),
            json!([{"binding":"CACHE","id":"cache"}]),
        );
        let worker = WorkerInput {
            script: "shop",
            artifact: &artifact,
        };
        let error = encode_app_config(&AppConfigInput {
            workers: &[worker],
            assets_root: Path::new("/assets"),
            secret_vars: &BTreeSet::new(),
        })
        .unwrap_err();
        assert!(
            error.contains("CACHE") && error.contains("duplicated"),
            "{error}"
        );
    }

    #[test]
    fn rejects_unsupported_workflow_inputs_and_mixed_error_modes() {
        for field in ["script_name", "schedules"] {
            let mut artifact = artifact();
            artifact.config.insert(
                "workflows".into(),
                json!([{"binding":"FLOW","name":"flow","class_name":"Flow",(field):"other"}]),
            );
            let worker = WorkerInput {
                script: "shop",
                artifact: &artifact,
            };
            let error = encode_app_config(&AppConfigInput {
                workers: &[worker],
                assets_root: Path::new("/assets"),
                secret_vars: &BTreeSet::new(),
            })
            .unwrap_err();
            assert!(error.contains("not supported"), "{field}: {error}");
        }

        let mut old_mode = artifact();
        old_mode.config.insert(
            "workflows".into(),
            json!([{"binding":"FLOW_OLD","name":"old-flow","class_name":"OldFlow"}]),
        );
        let mut preserve_mode = artifact();
        preserve_mode
            .config
            .insert("compatibility_date".into(), json!("2026-06-01"));
        preserve_mode.config.insert(
            "workflows".into(),
            json!([{"binding":"FLOW_NEW","name":"new-flow","class_name":"NewFlow"}]),
        );
        let workers = [
            WorkerInput {
                script: "old",
                artifact: &old_mode,
            },
            WorkerInput {
                script: "new",
                artifact: &preserve_mode,
            },
        ];
        let error = encode_app_config(&AppConfigInput {
            workers: &workers,
            assets_root: Path::new("/assets"),
            secret_vars: &BTreeSet::new(),
        })
        .unwrap_err();
        assert!(
            error.contains("agree on NonRetryableError compatibility mode"),
            "{error}"
        );
    }
}
