//! Artifacts: pre-built Workers staged with organismd before an App Commits
//! them. An Artifact is one JavaScript module, optional wasm modules, and
//! config already in celld's `wrangler.json` shapes (ADR 0004), plus the
//! staged Artifacts of the Co-hosted Workers it binds as services. It is
//! stored content-addressed under `_organism/artifacts/`.

use std::collections::BTreeMap;
use std::path::Path;

use anyhow::Context;
use base64::Engine as _;
use base64::engine::general_purpose::STANDARD as BASE64;
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};
use sha2::{Digest as _, Sha256};

/// Where staged Artifacts live in the bucket; `_` keeps it apart from every
/// App Prefix (ADR 0006).
const ARTIFACTS_PREFIX: &str = "_organism/artifacts";

/// Keys organismd writes into the generated `wrangler.json` itself, and keys
/// that only change celld's esbuild run, which `no_bundle` skips.
const RESERVED_CONFIG_KEYS: &[&str] = &["name", "main", "no_bundle", "define", "rules"];

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct Artifact {
    pub module: Module,
    #[serde(default)]
    pub wasm: Vec<Module>,
    /// celld `wrangler.json` keys, such as `compatibility_date`, `vars`, and
    /// bindings, already in celld's shapes.
    #[serde(default)]
    pub config: Map<String, Value>,
    /// The Co-hosted Workers this Worker binds as services: each script name
    /// its `services` config names, and the staged Artifact deployed under
    /// it. Left out of the JSON when empty, so the ids of Artifacts without
    /// any stay what they were.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub cohosted: BTreeMap<String, String>,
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
        let module = &self.module.name;
        if module.contains('/') || !(module.ends_with(".js") || module.ends_with(".mjs")) {
            return Err(format!(
                "module.name: {module:?} must be a file name ending in .js or .mjs"
            ));
        }
        validate_path(module).map_err(|error| format!("module.name: {error}"))?;
        let mut names = vec![module.as_str()];
        for (index, wasm) in self.wasm.iter().enumerate() {
            let field = format!("wasm[{index}]");
            validate_path(&wasm.name).map_err(|error| format!("{field}.name: {error}"))?;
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
        // Static assets need files an Artifact can't carry yet.
        if self.config.contains_key("assets") {
            return Err("config.assets: static assets are not supported in Artifacts".to_string());
        }
        for (script, id) in &self.cohosted {
            // Script names follow the same rules as App names.
            crate::app::validate_name(script).map_err(|_| {
                format!(
                    "cohosted: {script:?} is not a script name celld accepts; use 1 to 63 lowercase letters, digits, or dashes, starting and ending with a letter or digit"
                )
            })?;
            if !valid_id(id) {
                return Err(format!("cohosted.{script}: {id:?} is not an Artifact id"));
            }
        }
        // Every service binding must reach a Co-hosted Worker the Artifact
        // carries, or the Deployment would fail to load on every Node.
        for service in self.services()? {
            if !self.cohosted.contains_key(&service) {
                return Err(format!(
                    "config.services: service {service:?} is not in cohosted; stage its Worker and name its Artifact there"
                ));
            }
        }
        Ok(())
    }

    /// The script names the `services` config binds.
    fn services(&self) -> Result<Vec<String>, String> {
        let Some(services) = self.config.get("services") else {
            return Ok(Vec::new());
        };
        let invalid = || "config.services: must be an array of objects each naming a `service`";
        services
            .as_array()
            .ok_or_else(|| invalid().to_string())?
            .iter()
            .map(|service| {
                service
                    .get("service")
                    .and_then(Value::as_str)
                    .map(str::to_string)
                    .ok_or_else(|| invalid().to_string())
            })
            .collect()
    }

    /// The content address: a SHA-256 over the Artifact's JSON, whose object
    /// keys serialize in sorted order.
    pub fn id(&self) -> String {
        let json = serde_json::to_vec(self).expect("an Artifact serializes");
        Sha256::digest(&json)
            .iter()
            .map(|byte| format!("{byte:02x}"))
            .collect()
    }

    /// Writes the module, its wasm, and a `wrangler.json` that deploys them
    /// unbundled as `script` into `dir`.
    pub fn materialize(&self, script: &str, dir: &Path) -> anyhow::Result<()> {
        let mut config = self.config.clone();
        config.insert("name".into(), script.into());
        config.insert("main".into(), self.module.name.clone().into());
        config.insert("no_bundle".into(), true.into());
        write(
            &dir.join("wrangler.json"),
            serde_json::to_vec_pretty(&config)?,
        )?;
        write(&dir.join(&self.module.name), &self.module.content)?;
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
    id.len() == 64
        && id
            .bytes()
            .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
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

fn write(path: &Path, contents: impl AsRef<[u8]>) -> anyhow::Result<()> {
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
            ("/cohosted", json!({ "Helper": "0".repeat(64) })),
            ("/cohosted", json!({ "helper": "not-an-id" })),
            (
                "/config/services",
                json!([{ "binding": "HELPER", "service": "helper" }]),
            ),
            ("/config/services", json!({ "HELPER": "helper" })),
        ] {
            let mut body = hello();
            let (parent, field) = pointer.rsplit_once('/').unwrap();
            body.pointer_mut(parent).unwrap()[field] = value;
            assert!(artifact(body).validate().is_err(), "{pointer}");
        }
    }

    #[test]
    fn cohosted_workers_back_every_service_binding() {
        let mut body = hello();
        body["config"]["services"] = json!([{ "binding": "HELPER", "service": "helper" }]);
        body["cohosted"] = json!({ "helper": "a".repeat(64) });
        let bound = artifact(body);
        assert!(bound.validate().is_ok());
        assert_ne!(bound.id(), artifact(hello()).id());
        // An Artifact without Co-hosted Workers keeps the id it had before
        // they existed.
        let mut empty = hello();
        empty["cohosted"] = json!({});
        assert_eq!(artifact(empty).id(), artifact(hello()).id());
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
    }
}
