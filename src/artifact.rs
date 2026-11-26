//! Artifacts: pre-built Workers staged with organismd before an App Commits
//! them. An Artifact is one JavaScript module, optional wasm modules, and
//! config already in celld's `wrangler.json` shapes (ADR 0004), plus the
//! manifest of its static assets, whose bodies are staged on their own
//! (`assets`). An asset-only Artifact has no module and deploys as celld's
//! asset-only project. It is stored content-addressed under
//! `_organism/artifacts/`.

pub mod assets;
mod containers;
pub mod d1;

use std::collections::BTreeMap;
use std::path::Path;

use anyhow::Context;
use base64::Engine as _;
use base64::engine::general_purpose::STANDARD as BASE64;
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};

pub use containers::NODE_HEADROOM_MB;

/// Where staged Artifacts live in the bucket; `_` keeps it apart from every
/// App Prefix (ADR 0006).
const ARTIFACTS_PREFIX: &str = "_organism/artifacts";

/// Keys organismd writes into the generated `wrangler.json` itself, and keys
/// that only change celld's esbuild run, which `no_bundle` skips.
const RESERVED_CONFIG_KEYS: &[&str] = &["name", "main", "no_bundle", "define", "rules"];

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct Artifact {
    /// The JavaScript module; absent for an asset-only Worker, which celld
    /// serves without running code. Left out when absent, so the id of an
    /// Artifact with a module stays what it was.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub module: Option<Module>,
    #[serde(default)]
    pub wasm: Vec<Module>,
    /// celld `wrangler.json` keys, such as `compatibility_date`, `vars`, and
    /// bindings, already in celld's shapes.
    #[serde(default)]
    pub config: Map<String, Value>,
    /// The static assets `config.assets` serves. Left out when empty, so the
    /// id of an Artifact without assets stays what it was.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub assets: Vec<assets::Asset>,
    /// The D1 migrations of the databases `config.d1_databases` declares,
    /// each named by its path in the project (see [`d1`]). Left out when
    /// empty, so the id of an Artifact without them stays what it was.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub d1_migrations: Vec<Module>,
}

/// A module file: UTF-8 source for the JavaScript module, base64 for wasm.
#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct Module {
    pub name: String,
    pub content: String,
}

impl Artifact {
    pub fn validate(&self) -> Result<(), String> {
        let mut names = Vec::new();
        match &self.module {
            Some(module) => {
                let module = &module.name;
                if module.contains('/') || !(module.ends_with(".js") || module.ends_with(".mjs")) {
                    return Err(format!(
                        "module.name: {module:?} must be a file name ending in .js or .mjs"
                    ));
                }
                validate_path(module).map_err(|error| format!("module.name: {error}"))?;
                names.push(module.as_str());
            }
            None if !self.config.contains_key("assets") => {
                return Err(
                    "module: an Artifact without a module is an asset-only Worker, which needs config.assets"
                        .to_string(),
                );
            }
            None if !self.wasm.is_empty() => {
                return Err(
                    "wasm: an asset-only Worker, which has no module, has no wasm".to_string(),
                );
            }
            None => {}
        }
        for (index, wasm) in self.wasm.iter().enumerate() {
            let field = format!("wasm[{index}]");
            validate_path(&wasm.name).map_err(|error| format!("{field}.name: {error}"))?;
            if wasm.name.split('/').next() == Some(assets::DIRECTORY) {
                return Err(format!(
                    "{field}.name: {:?} is inside the {}/ directory organismd writes assets into",
                    wasm.name,
                    assets::DIRECTORY
                ));
            }
            if !wasm.name.ends_with(".wasm") {
                return Err(format!("{field}.name: {:?} must end in .wasm", wasm.name));
            }
            if names.contains(&wasm.name.as_str()) {
                return Err(format!("{field}.name: {:?} is used twice", wasm.name));
            }
            names.push(&wasm.name);
            BASE64
                .decode(&wasm.content)
                .map_err(|error| format!("{field}.content: not base64: {error}"))?;
        }
        for key in RESERVED_CONFIG_KEYS {
            if self.config.contains_key(*key) {
                return Err(format!(
                    "config.{key}: organismd sets this key itself; leave it out of the Artifact"
                ));
            }
        }
        assets::validate(&self.assets, self.config.get("assets"))?;
        // celld takes an image naming a file of the project for a Dockerfile.
        let served: Vec<String> = self
            .assets
            .iter()
            .map(|asset| format!("{}/{}", assets::DIRECTORY, asset.path))
            .collect();
        let mut files = names;
        files.push("wrangler.json");
        files.extend(served.iter().map(String::as_str));
        d1::validate(&self.config, &self.d1_migrations, &files)?;
        containers::validate(&self.config, &files)
    }

    /// The D1 databases the Artifact gives migrations for (see [`d1`]).
    pub fn d1_databases(&self) -> Vec<d1::Database> {
        d1::databases(&self.config, &self.d1_migrations)
    }

    /// The memory, in MB, a Node needs for the Artifact's containers: the
    /// largest instance type it declares plus celld's own headroom, or
    /// `None` when it declares no container.
    pub fn container_memory_mb(&self) -> Option<u64> {
        containers::largest_memory_mb(&self.config).map(|largest| largest + NODE_HEADROOM_MB)
    }

    /// The content address: a SHA-256 over the Artifact's JSON, whose object
    /// keys serialize in sorted order.
    pub fn id(&self) -> String {
        let json = serde_json::to_vec(self).expect("an Artifact serializes");
        crate::token::sha256_hex(&json)
    }

    /// The Artifact with `vars` added to its Worker vars. A name the Artifact
    /// already has is refused, so a Commit never silently overrides it. An
    /// asset-only Artifact runs no code to hand them to, so it is unchanged.
    pub fn with_vars(mut self, vars: &BTreeMap<String, String>) -> Result<Self, String> {
        if vars.is_empty() || self.module.is_none() {
            return Ok(self);
        }
        let own = self
            .config
            .entry("vars")
            .or_insert_with(|| Value::Object(Map::new()));
        let Value::Object(own) = own else {
            return Err("config.vars: the Artifact's vars must be an object".to_string());
        };
        for (name, value) in vars {
            if own.contains_key(name) {
                return Err(format!("vars.{name}: the Artifact already sets this var"));
            }
            own.insert(name.clone(), value.clone().into());
        }
        Ok(self)
    }

    /// The script each of the Artifact's service bindings reaches, as its
    /// `config.services` names it.
    pub fn service_targets(&self) -> Vec<&str> {
        let services = self.config.get("services").and_then(Value::as_array);
        (services.into_iter().flatten())
            .filter_map(|service| service.get("service").and_then(Value::as_str))
            .collect()
    }

    /// The Artifact with every service binding that reaches the script
    /// `from` reaching `to` instead, for a legacy record's rollback
    /// (REGISTRY-COMPAT (ADR 0013)).
    pub fn retarget_services(mut self, from: &str, to: &str) -> Self {
        let services = self
            .config
            .get_mut("services")
            .and_then(Value::as_array_mut);
        for service in services.into_iter().flatten() {
            if let Some(target) = service.get_mut("service")
                && target.as_str() == Some(from)
            {
                *target = to.into();
            }
        }
        self
    }

    /// Writes the module, its wasm, and a `wrangler.json` that deploys them
    /// unbundled as `script` into `dir`, or, for an asset-only Artifact, one
    /// with no `main`, which celld deploys as an asset-only project. With
    /// `config.assets`, it also creates the empty asset directory
    /// `assets.directory` names; the bodies are the caller's to write there.
    pub fn materialize(&self, script: &str, dir: &Path) -> anyhow::Result<()> {
        let mut config = self.config.clone();
        config.insert("name".into(), script.into());
        if let Some(module) = &self.module {
            config.insert("main".into(), module.name.clone().into());
            config.insert("no_bundle".into(), true.into());
        }
        if let Some(Value::Object(served)) = config.get_mut("assets") {
            served.insert("directory".into(), assets::DIRECTORY.into());
            let directory = dir.join(assets::DIRECTORY);
            std::fs::create_dir_all(&directory)
                .with_context(|| format!("create {}", directory.display()))?;
        }
        write(
            &dir.join("wrangler.json"),
            serde_json::to_vec_pretty(&config)?,
        )?;
        if let Some(module) = &self.module {
            write(&dir.join(&module.name), &module.content)?;
        }
        for wasm in &self.wasm {
            let bytes = BASE64.decode(&wasm.content).context("decode wasm")?;
            write(&dir.join(&wasm.name), bytes)?;
        }
        Ok(())
    }
}

/// The bucket key an Artifact with this id is stored under.
pub fn key(id: &str) -> String {
    format!("{ARTIFACTS_PREFIX}/{id}.json")
}

/// Whether `id` could be an Artifact id, so it is safe inside a bucket key.
pub fn valid_id(id: &str) -> bool {
    crate::token::is_sha256_hex(id)
}

/// A relative path whose every component is a plain file or directory name.
fn validate_path(path: &str) -> Result<(), String> {
    let component_ok = |component: &str| {
        !component.is_empty()
            && component != "."
            && component != ".."
            && component
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || b"._-".contains(&byte))
    };
    if path.split('/').all(component_ok) {
        Ok(())
    } else {
        Err(format!(
            "{path:?} must be a relative path of letters, digits, '.', '_' and '-'"
        ))
    }
}

pub(crate) fn write(path: &Path, contents: impl AsRef<[u8]>) -> anyhow::Result<()> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent).with_context(|| format!("create {}", parent.display()))?;
    }
    std::fs::write(path, contents).with_context(|| format!("write {}", path.display()))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn artifact(value: Value) -> Artifact {
        serde_json::from_value(value).unwrap()
    }

    fn hello() -> Value {
        json!({
            "module": { "name": "index.js", "content": "export default {};" },
            "wasm": [{ "name": "lib/add.wasm", "content": BASE64.encode(b"\0asm") }],
            "config": { "compatibility_date": "2026-09-01", "vars": { "A": "1", "B": "2" } },
        })
    }

    #[test]
    fn refuses_a_container_image_naming_a_materialized_file() {
        for image in ["index.js", "lib/add.wasm", "wrangler.json", "assets/app.js"] {
            let mut body = hello();
            body["config"]["durable_objects"] =
                json!({ "bindings": [{ "name": "BOX", "class_name": "Box" }] });
            body["config"]["migrations"] = json!([{ "tag": "v1", "new_sqlite_classes": ["Box"] }]);
            body["config"]["assets"] = json!({ "binding": "ASSETS" });
            body["assets"] = json!([{ "path": "app.js", "sha256": "a".repeat(64), "size": 1 }]);
            body["config"]["containers"] = json!([{ "class_name": "Box", "image": image }]);
            let error = artifact(body).validate().unwrap_err();
            assert!(error.contains("Dockerfile"), "{image}: {error}");
        }
    }

    #[test]
    fn ids_follow_content_not_key_order() {
        let a = artifact(hello());
        let mut reordered = hello();
        reordered["config"] =
            json!({ "vars": { "B": "2", "A": "1" }, "compatibility_date": "2026-09-01" });
        assert_eq!(a.id(), artifact(reordered).id());
        assert!(valid_id(&a.id()));

        let mut changed = hello();
        changed["module"]["content"] = "export default { x: 1 };".into();
        assert_ne!(a.id(), artifact(changed).id());

        // An empty manifest serializes as before; any asset changes the id.
        let mut empty = hello();
        empty["assets"] = json!([]);
        assert_eq!(a.id(), artifact(empty).id());
        let mut with_assets = hello();
        with_assets["config"]["assets"] = json!({});
        with_assets["assets"] = json!([{ "path": "a.txt", "sha256": "a".repeat(64), "size": 1 }]);
        let first = artifact(with_assets.clone()).id();
        with_assets["assets"][0]["sha256"] = "b".repeat(64).into();
        assert_ne!(first, artifact(with_assets).id());
    }

    #[test]
    fn refuses_unsafe_names_and_reserved_keys() {
        assert!(artifact(hello()).validate().is_ok());
        for (pointer, value) in [
            ("/module/name", json!("../index.js")),
            ("/module/name", json!("dir/index.js")),
            ("/module/name", json!("index.ts")),
            ("/wasm/0/name", json!("../add.wasm")),
            ("/wasm/0/name", json!("add.txt")),
            ("/wasm/0/name", json!("index.js")),
            ("/wasm/0/content", json!("not base64!")),
            ("/config/main", json!("other.js")),
            ("/config/no_bundle", json!(false)),
            ("/config/assets", json!({ "directory": "public" })),
            ("/wasm/0/name", json!("assets/add.wasm")),
        ] {
            let mut body = hello();
            let (parent, field) = pointer.rsplit_once('/').unwrap();
            body.pointer_mut(parent).unwrap()[field] = value;
            assert!(artifact(body).validate().is_err(), "{pointer}");
        }
    }

    #[test]
    fn adds_commit_vars_without_overriding_its_own() {
        let vars = BTreeMap::from([("TOKEN".to_string(), "t".to_string())]);
        let added = artifact(hello()).with_vars(&vars).unwrap();
        assert_eq!(
            added.config["vars"],
            json!({ "A": "1", "B": "2", "TOKEN": "t" })
        );

        let mut bare = hello();
        bare["config"] = json!({});
        let added = artifact(bare).with_vars(&vars).unwrap();
        assert_eq!(added.config["vars"], json!({ "TOKEN": "t" }));

        let clash = BTreeMap::from([("A".to_string(), "x".to_string())]);
        assert!(artifact(hello()).with_vars(&clash).is_err());
    }

    #[test]
    fn retargets_the_service_bindings_reaching_one_script() {
        let mut body = hello();
        body["config"]["services"] = json!([
            { "binding": "API", "service": "api" },
            { "binding": "OTHER", "service": "other", "entrypoint": "Named" },
        ]);
        let artifact = artifact(body);
        assert_eq!(artifact.service_targets(), ["api", "other"]);
        let retargeted = artifact.retarget_services("api", "shop");
        assert_eq!(
            retargeted.config["services"],
            json!([
                { "binding": "API", "service": "shop" },
                { "binding": "OTHER", "service": "other", "entrypoint": "Named" },
            ])
        );
    }

    #[test]
    fn materializes_an_unbundled_project() {
        let dir = tempfile::TempDir::new().unwrap();
        artifact(hello()).materialize("shop", dir.path()).unwrap();
        let config: Value =
            serde_json::from_slice(&std::fs::read(dir.path().join("wrangler.json")).unwrap())
                .unwrap();
        assert_eq!(config["name"], "shop");
        assert_eq!(config["main"], "index.js");
        assert_eq!(config["no_bundle"], true);
        assert_eq!(config["vars"]["A"], "1");
        assert_eq!(
            std::fs::read(dir.path().join("lib/add.wasm")).unwrap(),
            b"\0asm"
        );
        assert!(config.get("assets").is_none());
        assert!(!dir.path().join(assets::DIRECTORY).exists());
    }

    fn asset_only() -> Value {
        json!({
            "config": { "compatibility_date": "2026-09-01", "assets": { "binding": "ASSETS" } },
            "assets": [{ "path": "index.html", "sha256": "a".repeat(64), "size": 1 }],
        })
    }

    #[test]
    fn takes_an_asset_only_artifact_only_with_assets_and_no_wasm() {
        assert!(artifact(asset_only()).validate().is_ok());
        let mut no_assets = asset_only();
        no_assets["config"] = json!({ "compatibility_date": "2026-09-01" });
        no_assets["assets"] = json!([]);
        let error = artifact(no_assets).validate().unwrap_err();
        assert!(error.contains("asset-only"), "{error}");
        let mut wasm = asset_only();
        wasm["wasm"] = json!([{ "name": "add.wasm", "content": BASE64.encode(b"\0asm") }]);
        let error = artifact(wasm).validate().unwrap_err();
        assert!(error.contains("asset-only"), "{error}");
    }

    #[test]
    fn materializes_an_asset_only_project_without_main_or_vars() {
        let dir = tempfile::TempDir::new().unwrap();
        let vars = BTreeMap::from([("TOKEN".to_string(), "t".to_string())]);
        let artifact = artifact(asset_only()).with_vars(&vars).unwrap();
        artifact.materialize("site", dir.path()).unwrap();
        let config: Value =
            serde_json::from_slice(&std::fs::read(dir.path().join("wrangler.json")).unwrap())
                .unwrap();
        assert_eq!(config["name"], "site");
        assert!(config.get("main").is_none());
        assert!(config.get("no_bundle").is_none());
        assert!(config.get("vars").is_none());
        assert!(dir.path().join(assets::DIRECTORY).is_dir());
    }

    #[test]
    fn materializes_the_asset_directory() {
        let dir = tempfile::TempDir::new().unwrap();
        let mut body = hello();
        body["config"]["assets"] = json!({ "binding": "ASSETS" });
        artifact(body).materialize("shop", dir.path()).unwrap();
        let config: Value =
            serde_json::from_slice(&std::fs::read(dir.path().join("wrangler.json")).unwrap())
                .unwrap();
        assert_eq!(
            config["assets"],
            json!({ "binding": "ASSETS", "directory": assets::DIRECTORY })
        );
        assert!(dir.path().join(assets::DIRECTORY).is_dir());
    }
}
