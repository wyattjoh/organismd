//! Deterministic App Config production from content-addressed Artifacts.

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};

use capnp::message::{Builder, HeapAllocator};
use serde_json::{Map, Value};
use sha2::{Digest, Sha256};

use crate::app_config::{ClassId, ClassKeys, RequestedClass, resolve_class_keys};
use crate::artifact::Artifact;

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
    /// the caller supplies this explicitly. Native secret values are not available until INFRA-447.
    pub secret_vars: &'a BTreeSet<(String, String)>,
    /// Registry-held class keys, including retired Durable Object classes.
    pub held_class_keys: &'a ClassKeys,
    /// Current class declarations and explicit rename/transfer sources for this Config.
    pub requested_classes: &'a [RequestedClass],
}

/// Public and Operator HTTP socket routes.
pub struct SocketBindings {
    pub public_name: String,
    pub public_service: String,
    pub operator_name: String,
    pub operator_service: String,
}

impl Default for SocketBindings {
    fn default() -> Self {
        Self {
            public_name: "public".into(),
            public_service: "shop".into(),
            operator_name: "operator".into(),
            operator_service: "shop".into(),
        }
    }
}

/// workerd Cluster settings that are supplied by the Instance lifecycle.
pub struct ClusterSettings {
    pub bucket: String,
    pub bucket_options: Vec<String>,
    pub key: String,
}

impl Default for ClusterSettings {
    fn default() -> Self {
        Self {
            bucket: "s3://test-bucket/shop".into(),
            bucket_options: Vec::new(),
            key: "test-cluster-key-that-is-at-least-32-bytes".into(),
        }
    }
}

/// The exact encoded Config and its content hash.
#[derive(Debug)]
pub struct EncodedConfig {
    pub bytes: Vec<u8>,
    pub version: String,
    /// Registry map after applying the current class requests.
    pub class_keys: ClassKeys,
}

/// Encodes a deterministic Cap'n Proto Config using the vendored workerd schema.
pub fn encode_app_config(input: &AppConfigInput<'_>) -> Result<EncodedConfig, String> {
    encode_app_config_with_runtime(
        input,
        &SocketBindings::default(),
        &ClusterSettings::default(),
    )
}

/// Encodes a Config with Instance socket routes and Cluster settings.
pub fn encode_app_config_with_runtime(
    input: &AppConfigInput<'_>,
    sockets: &SocketBindings,
    cluster: &ClusterSettings,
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
    }
    let requested_ids = input
        .requested_classes
        .iter()
        .map(|class| class.id.clone())
        .collect::<BTreeSet<_>>();
    let mut declared_ids = BTreeSet::new();
    for worker in input.workers {
        for binding in durable_object_bindings(worker.artifact)? {
            if binding.get("script_name").is_some() {
                continue;
            }
            let class_name = binding
                .get("class_name")
                .and_then(Value::as_str)
                .ok_or_else(|| {
                    "durable_objects.bindings[].class_name must be a string".to_string()
                })?;
            declared_ids.insert(ClassId::new(worker.script, class_name));
        }
    }
    if declared_ids != requested_ids {
        return Err("requested Durable Object classes do not match Artifact bindings".into());
    }
    let (class_keys, assignments) =
        resolve_class_keys(input.held_class_keys, input.requested_classes)?;
    let bytes = encode_config(input, &assignments, sockets, cluster, false)?;
    let version = hex_digest(&encode_config(input, &assignments, sockets, cluster, true)?);
    Ok(EncodedConfig {
        bytes,
        version,
        class_keys,
    })
}

fn encode_config(
    input: &AppConfigInput<'_>,
    class_keys: &BTreeMap<ClassId, String>,
    sockets: &SocketBindings,
    cluster: &ClusterSettings,
    redact_secrets: bool,
) -> Result<Vec<u8>, String> {
    let mut message = Builder::new(HeapAllocator::new());
    let mut config = message.init_root::<crate::workerd_capnp::config::Builder<'_>>();
    let workers = input.workers;
    let worker_service_count = workers
        .iter()
        .filter(|worker| worker.artifact.module.is_some())
        .count();
    let asset_service_count = workers
        .iter()
        .filter(|worker| worker.artifact.config.contains_key("assets"))
        .count();
    let total_services = worker_service_count + asset_service_count;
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
            let generated = format!("{}-assets", worker.script);
            if !names.insert(generated.clone()) {
                return Err(format!(
                    "generated assets service name {generated:?} collides with another service"
                ));
            }
        }
        validate_binding_names(worker.artifact)?;
    }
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
        let owned_objects = durable_objects
            .iter()
            .filter(|binding| binding.get("script_name").is_none())
            .collect::<Vec<_>>();
        let asset = config.get("assets");
        let binding_count = vars.len()
            + service_bindings.len()
            + worker_loaders.len()
            + durable_objects.len()
            + usize::from(asset.is_some());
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
            if !class_keys.contains_key(&id) {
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
            let mut binding = bindings.reborrow().get(binding_index as u32);
            binding.set_name(binding_name);
            let mut designator = binding.init_service();
            designator.set_name(service_name);
            if let Some(entrypoint) = service_binding.get("entrypoint").and_then(Value::as_str) {
                designator.set_entrypoint(entrypoint);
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
        if let Some(assets) = asset {
            let binding = assets
                .get("binding")
                .and_then(Value::as_str)
                .ok_or_else(|| "assets.binding must be a string".to_string())?;
            let asset_service_name = format!("{}-assets", worker.script);
            let mut binding_config = bindings.get(binding_index as u32);
            binding_config.set_name(binding);
            let mut designator = binding_config.init_service();
            designator.set_name(&asset_service_name);
            designator.set_entrypoint("AssetWorker");
        }
        let mut namespaces = target
            .reborrow()
            .init_durable_object_namespaces(owned_objects.len() as u32);
        for (index, durable_object) in owned_objects.iter().enumerate() {
            let class_name = durable_object
                .get("class_name")
                .and_then(Value::as_str)
                .ok_or_else(|| {
                    "durable_objects.bindings[].class_name must be a string".to_string()
                })?;
            let id = ClassId::new(worker.script, class_name);
            let key = class_keys.get(&id).ok_or_else(|| {
                format!(
                    "no uniqueKey was resolved for {class_name:?} in {:?}",
                    worker.script
                )
            })?;
            let mut namespace = namespaces.reborrow().get(index as u32);
            namespace.set_class_name(class_name);
            namespace.set_unique_key(key);
        }
    }
    let mut asset_index = 0;
    for worker in workers {
        let Some(assets) = worker.artifact.config.get("assets") else {
            continue;
        };
        let service_name = format!("{}-assets", worker.script);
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
    write_sockets(&mut config, sockets);
    write_cluster(&mut config, cluster, redact_secrets);
    Ok(capnp::serialize::write_message_to_words(&message))
}

fn write_sockets(config: &mut crate::workerd_capnp::config::Builder<'_>, sockets: &SocketBindings) {
    let mut list = config.reborrow().init_sockets(2);
    let mut public = list.reborrow().get(0);
    public.set_name(&sockets.public_name);
    public.reborrow().init_http();
    public.init_service().set_name(&sockets.public_service);
    let mut operator = list.get(1);
    operator.set_name(&sockets.operator_name);
    operator.reborrow().init_http();
    operator.init_service().set_name(&sockets.operator_service);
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

fn validate_binding_names(artifact: &Artifact) -> Result<(), String> {
    let mut names = BTreeSet::new();
    for name in object(artifact.config.get("vars"), "vars")?.keys() {
        if !names.insert(name.as_str()) {
            return Err(format!("Worker binding name {name:?} is duplicated"));
        }
    }
    for binding in array(artifact.config.get("services"), "services")? {
        insert_binding_name(&mut names, binding, "services")?;
    }
    for binding in durable_object_bindings(artifact)? {
        insert_binding_name(&mut names, binding, "durable_objects.bindings")?;
    }
    for binding in array(artifact.config.get("worker_loaders"), "worker_loaders")? {
        insert_binding_name(&mut names, binding, "worker_loaders")?;
    }
    if let Some(assets) = artifact.config.get("assets") {
        let name = assets
            .get("binding")
            .and_then(Value::as_str)
            .ok_or_else(|| "assets.binding must be a string".to_string())?;
        if !names.insert(name) {
            return Err(format!("Worker binding name {name:?} is duplicated"));
        }
    }
    Ok(())
}

fn insert_binding_name<'a>(
    names: &mut BTreeSet<&'a str>,
    binding: &'a Value,
    field: &str,
) -> Result<(), String> {
    let name = binding
        .get("binding")
        .or_else(|| binding.get("name"))
        .and_then(Value::as_str)
        .ok_or_else(|| format!("config.{field}[].binding must be a string"))?;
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
        let class_keys = ClassKeys::default();
        let requested_classes = [];
        let input = AppConfigInput {
            workers: std::slice::from_ref(&worker),
            assets_root: Path::new("/assets"),
            secret_vars: &BTreeSet::new(),
            held_class_keys: &class_keys,
            requested_classes: &requested_classes,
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
        assert_eq!(services.len(), 1);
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
        let class_keys = ClassKeys::default();
        let requested_classes = [];
        let one = encode_app_config(&AppConfigInput {
            workers: &workers_one,
            assets_root: Path::new("/assets"),
            secret_vars: &secret_vars,
            held_class_keys: &class_keys,
            requested_classes: &requested_classes,
        })
        .unwrap();
        let two = encode_app_config(&AppConfigInput {
            workers: &workers_two,
            assets_root: Path::new("/assets"),
            secret_vars: &secret_vars,
            held_class_keys: &class_keys,
            requested_classes: &requested_classes,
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
            held_class_keys: &class_keys,
            requested_classes: &requested_classes,
        })
        .unwrap();
        assert_ne!(two.version, three.version);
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
            held_class_keys: &ClassKeys::default(),
            requested_classes: &[],
        };
        let sockets = SocketBindings::default();
        let one_cluster = ClusterSettings {
            bucket: "s3://bucket/shop".into(),
            bucket_options: vec![
                "aws_credentials_file=/var/run/one".into(),
                "aws_region=auto".into(),
            ],
            key: "first-secret-cluster-key-long-enough".into(),
        };
        let two_cluster = ClusterSettings {
            bucket: "s3://bucket/shop".into(),
            bucket_options: vec![
                "aws_region=auto".into(),
                "aws_credentials_file=/var/run/two".into(),
            ],
            key: "second-secret-cluster-key-long-enough".into(),
        };
        let one = encode_app_config_with_runtime(&input, &sockets, &one_cluster).unwrap();
        let two = encode_app_config_with_runtime(&input, &sockets, &two_cluster).unwrap();
        assert_ne!(one.bytes, two.bytes);
        assert_eq!(one.version, two.version);
    }

    #[test]
    fn emits_registry_resolved_durable_object_namespace_and_binding() {
        let mut artifact = artifact();
        artifact.config.insert(
            "durable_objects".into(),
            json!({"bindings":[{"name":"COUNTER","class_name":"Counter"}]}),
        );
        let worker = WorkerInput {
            script: "shop",
            artifact: &artifact,
        };
        let held = ClassKeys::default();
        let class_id = ClassId::new("shop", "Counter");
        let requested = [RequestedClass {
            id: class_id.clone(),
            renamed_from: None,
        }];
        let input = AppConfigInput {
            workers: &[worker],
            assets_root: Path::new("/assets"),
            secret_vars: &BTreeSet::new(),
            held_class_keys: &held,
            requested_classes: &requested,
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
                "assets":{"binding":"ASSETS", "html_handling":"auto-trailing-slash"}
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
            held_class_keys: &ClassKeys::default(),
            requested_classes: &[],
        };
        let sockets = SocketBindings {
            public_name: "public".into(),
            public_service: "site-assets".into(),
            operator_name: "operator".into(),
            operator_service: "site-assets".into(),
        };
        let encoded =
            encode_app_config_with_runtime(&input, &sockets, &ClusterSettings::default()).unwrap();
        let different_root_input = AppConfigInput {
            workers: input.workers,
            assets_root: Path::new("/different/assets/root"),
            secret_vars: input.secret_vars,
            held_class_keys: input.held_class_keys,
            requested_classes: input.requested_classes,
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
        let held = ClassKeys::default();
        let input = AppConfigInput {
            workers: &workers,
            assets_root: Path::new("/assets"),
            secret_vars: &BTreeSet::new(),
            held_class_keys: &held,
            requested_classes: &[],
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
        let held = ClassKeys::default();
        let input = AppConfigInput {
            workers: &[worker],
            assets_root: Path::new("/assets"),
            secret_vars: &BTreeSet::new(),
            held_class_keys: &held,
            requested_classes: &[],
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
            held_class_keys: &held,
            requested_classes: &[],
        };
        assert!(
            encode_app_config(&input)
                .unwrap_err()
                .contains("binding name")
        );
    }

    #[test]
    fn refuses_reserved_and_duplicate_worker_service_names() {
        let artifact = artifact();
        for scripts in [["shop", "shop"], ["__organism-router", "api"]] {
            let workers = scripts.map(|script| WorkerInput {
                script,
                artifact: &artifact,
            });
            let class_keys = ClassKeys::default();
            let requested_classes = [];
            let input = AppConfigInput {
                workers: &workers,
                assets_root: Path::new("/assets"),
                secret_vars: &BTreeSet::new(),
                held_class_keys: &class_keys,
                requested_classes: &requested_classes,
            };
            assert!(encode_app_config(&input).is_err());
        }
    }
}
