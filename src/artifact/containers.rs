//! An Artifact's `containers`: Durable Object classes that each supervise a
//! container on the Node that owns the cell, in celld's shape. organismd
//! can't carry a Dockerfile to `celld deploy`, so every image is a registry
//! reference the host's engine pulls.

use serde_json::{Map, Value};

/// The keys a `containers` entry may set. celld also accepts `name`, which
/// it ignores.
const KEYS: &[&str] = &[
    "class_name",
    "image",
    "instance_type",
    "max_instances",
    "runtime",
];

/// The type a class without an `instance_type` runs as, as on Cloudflare.
const DEFAULT_INSTANCE_TYPE: &str = "dev";

/// What a Node needs on top of its largest container: celld's own memory.
/// A Node counts every running container's cap as committed memory, so a
/// limit below this sheds cells for good.
pub const NODE_HEADROOM_MB: u64 = 256;

/// The memory cap, in MiB, of each instance type celld knows
/// (`crates/celld/container.rs` `instance_resources`).
fn instance_memory_mb(instance_type: &str) -> Option<u64> {
    Some(match instance_type {
        "lite" | "dev" => 256,
        "basic" => 1024,
        "standard-1" | "standard" => 4 * 1024,
        "standard-2" => 6 * 1024,
        "standard-3" => 8 * 1024,
        "standard-4" => 12 * 1024,
        _ => return None,
    })
}

/// Checks `config.containers`, where `files` are the paths the Artifact
/// materializes, which celld would take for a Dockerfile.
pub fn validate(config: &Map<String, Value>, files: &[&str]) -> Result<(), String> {
    let Some(containers) = config.get("containers") else {
        return Ok(());
    };
    let containers = containers
        .as_array()
        .ok_or("config.containers: must be an array")?;
    let classes = durable_object_classes(config);
    let sqlite = sqlite_classes(config);
    let mut seen = Vec::new();
    for (index, entry) in containers.iter().enumerate() {
        let field = format!("config.containers[{index}]");
        let entry = entry
            .as_object()
            .ok_or_else(|| format!("{field}: must be an object"))?;
        if let Some(key) = entry.keys().find(|key| !KEYS.contains(&key.as_str())) {
            return Err(format!(
                "{field}.{key}: not a container setting; use {}",
                KEYS.join(", ")
            ));
        }
        let class = entry
            .get("class_name")
            .and_then(Value::as_str)
            .filter(|class| !class.is_empty())
            .ok_or_else(|| format!("{field}.class_name: must be a string"))?;
        if !classes.contains(&class) {
            return Err(format!(
                "{field}.class_name: {class:?} is not a Durable Object class of this Worker; bind it in durable_objects.bindings"
            ));
        }
        if !sqlite.contains(&class) {
            return Err(format!(
                "{field}.class_name: {class:?} must be SQLite-backed; add it to a migration's new_sqlite_classes"
            ));
        }
        if seen.contains(&class) {
            return Err(format!(
                "{field}.class_name: {class:?} has a container twice"
            ));
        }
        seen.push(class);
        let image = entry
            .get("image")
            .and_then(Value::as_str)
            .ok_or_else(|| format!("{field}.image: must be a string"))?;
        check_image(image, files).map_err(|error| format!("{field}.image: {error}"))?;
        if let Some(instance_type) = entry.get("instance_type") {
            let known = instance_type.as_str().and_then(instance_memory_mb);
            if known.is_none() {
                return Err(format!(
                    "{field}.instance_type: {instance_type} is not an instance type; use lite, basic, standard-1, standard-2, standard-3 or standard-4"
                ));
            }
        }
        if entry
            .get("max_instances")
            .is_some_and(|max| max.as_u64().is_none())
        {
            return Err(format!(
                "{field}.max_instances: must be a non-negative integer"
            ));
        }
        if let Some(runtime) = entry.get("runtime") {
            let named = runtime.as_str().is_some_and(|runtime| {
                !runtime.is_empty()
                    && runtime
                        .bytes()
                        .all(|byte| byte.is_ascii_alphanumeric() || b"._-".contains(&byte))
            });
            if !named {
                return Err(format!(
                    "{field}.runtime: must name an OCI runtime the host's engine has, such as runsc"
                ));
            }
        }
    }
    Ok(())
}

/// The memory, in MB, of the largest container any class of a valid
/// `config` declares, or `None` without containers.
pub fn largest_memory_mb(config: &Map<String, Value>) -> Option<u64> {
    config
        .get("containers")?
        .as_array()?
        .iter()
        .filter_map(|entry| {
            let instance_type = entry
                .get("instance_type")
                .and_then(Value::as_str)
                .unwrap_or(DEFAULT_INSTANCE_TYPE);
            instance_memory_mb(instance_type)
        })
        .max()
}

/// The classes the Worker's own Durable Object bindings name.
fn durable_object_classes(config: &Map<String, Value>) -> Vec<&str> {
    config
        .get("durable_objects")
        .and_then(|objects| objects.get("bindings"))
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter(|binding| binding.get("script_name").is_none())
        .filter_map(|binding| binding.get("class_name")?.as_str())
        .collect()
}

/// The classes any migration adds as SQLite-backed.
fn sqlite_classes(config: &Map<String, Value>) -> Vec<&str> {
    config
        .get("migrations")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(|migration| migration.get("new_sqlite_classes")?.as_array())
        .flatten()
        .filter_map(Value::as_str)
        .collect()
}

/// Accepts only an image reference the engine can pull: `[registry/]path
/// [:tag][@digest]` as the distribution reference grammar spells it.
fn check_image(image: &str, files: &[&str]) -> Result<(), String> {
    let dockerfile = image.starts_with(['.', '/', '~'])
        || image.to_ascii_lowercase().contains("dockerfile")
        || files.contains(&image);
    if dockerfile {
        return Err(format!(
            "{image:?} looks like a Dockerfile or a file path; organismd can't build images, so push it to a registry the host can pull and name the image reference"
        ));
    }
    if reference_ok(image) {
        Ok(())
    } else {
        Err(format!(
            "{image:?} is not a registry image reference, such as docker.io/library/nginx:1.27 or ghcr.io/owner/app@sha256:…"
        ))
    }
}

fn reference_ok(image: &str) -> bool {
    let (name, digest) = match image.split_once('@') {
        Some((name, digest)) => (name, Some(digest)),
        None => (image, None),
    };
    if !digest.is_none_or(digest_ok) {
        return false;
    }
    // A tag's `:` comes after the last `/`; one before it is a port.
    let (name, tag) = match name.rsplit_once(':') {
        Some((head, tag)) if !tag.contains('/') => (head, Some(tag)),
        _ => (name, None),
    };
    if !tag.is_none_or(tag_ok) || name.is_empty() || name.len() > 255 {
        return false;
    }
    let mut components: Vec<&str> = name.split('/').collect();
    let first = components[0];
    if components.len() > 1
        && (first.contains(['.', ':']) || first == "localhost")
        && !domain_ok(first)
    {
        return false;
    }
    if components.len() > 1 && (first.contains(['.', ':']) || first == "localhost") {
        components.remove(0);
    }
    components
        .iter()
        .all(|component| path_component_ok(component))
}

/// `[a-z0-9]+` runs joined by `.`, `_`, `__` or any number of `-`.
fn path_component_ok(component: &str) -> bool {
    let bytes = component.as_bytes();
    let alnum = |byte: u8| byte.is_ascii_lowercase() || byte.is_ascii_digit();
    let (Some(&first), Some(&last)) = (bytes.first(), bytes.last()) else {
        return false;
    };
    if !alnum(first) || !alnum(last) {
        return false;
    }
    let mut separator = String::new();
    for &byte in bytes {
        if alnum(byte) {
            if !matches!(separator.as_str(), "" | "." | "_" | "__")
                && !separator.bytes().all(|byte| byte == b'-')
            {
                return false;
            }
            separator.clear();
        } else if b"._-".contains(&byte) {
            separator.push(byte as char);
        } else {
            return false;
        }
    }
    true
}

/// A host name or address with an optional port.
fn domain_ok(domain: &str) -> bool {
    let (host, port) = match domain.rsplit_once(':') {
        Some((host, port)) => (host, Some(port)),
        None => (domain, None),
    };
    let port_ok = port.is_none_or(|port| {
        !port.is_empty() && port.len() <= 5 && port.bytes().all(|byte| byte.is_ascii_digit())
    });
    let label_ok = |label: &str| {
        !label.is_empty()
            && !label.starts_with('-')
            && !label.ends_with('-')
            && label
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || byte == b'-')
    };
    port_ok && host.split('.').all(label_ok)
}

/// `[\w][\w.-]{0,127}`
fn tag_ok(tag: &str) -> bool {
    let word = |byte: u8| byte.is_ascii_alphanumeric() || byte == b'_';
    tag.len() <= 128
        && tag.bytes().next().is_some_and(word)
        && tag.bytes().all(|byte| word(byte) || b".-".contains(&byte))
}

/// `algorithm:hex`, such as `sha256:` and 64 hex digits.
fn digest_ok(digest: &str) -> bool {
    let Some((algorithm, hex)) = digest.split_once(':') else {
        return false;
    };
    !algorithm.is_empty()
        && algorithm
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || b"+._-".contains(&byte))
        && hex.len() >= 32
        && hex.bytes().all(|byte| byte.is_ascii_hexdigit())
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn config(containers: Value) -> Map<String, Value> {
        let value = json!({
            "durable_objects": { "bindings": [
                { "name": "BOX", "class_name": "Box" },
                { "name": "KV_LIKE", "class_name": "Plain" },
                { "name": "OTHER", "class_name": "Theirs", "script_name": "other" },
            ] },
            "migrations": [{ "tag": "v1", "new_sqlite_classes": ["Box", "Theirs"], "new_classes": ["Plain"] }],
            "containers": containers,
        });
        value.as_object().unwrap().clone()
    }

    fn entry(fields: Value) -> Value {
        let mut entry = json!({ "class_name": "Box", "image": "docker.io/library/busybox:1.37" });
        for (key, value) in fields.as_object().unwrap() {
            entry[key] = value.clone();
        }
        entry
    }

    #[test]
    fn accepts_registry_images_in_celld_shape() {
        let accepted = config(json!([entry(json!({
            "instance_type": "basic",
            "max_instances": 3,
            "runtime": "runsc",
        }))]));
        assert_eq!(validate(&accepted, &["worker.js"]), Ok(()));
        assert_eq!(largest_memory_mb(&accepted), Some(1024));
        assert_eq!(
            largest_memory_mb(&config(json!([entry(json!({}))]))),
            Some(256)
        );
        assert_eq!(largest_memory_mb(&Map::new()), None);
        for image in [
            "busybox",
            "library/busybox:latest",
            "ghcr.io/owner/app:v1.2",
            "localhost:5000/app",
            "registry.example.com:443/team/app-name__x@sha256:0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef",
        ] {
            let config = config(json!([entry(json!({ "image": image }))]));
            assert_eq!(validate(&config, &[]), Ok(()), "{image}");
        }
    }

    #[test]
    fn refuses_dockerfiles_and_malformed_references() {
        for image in [
            "./Dockerfile",
            "Dockerfile",
            "docker/app.dockerfile",
            "/srv/app",
            "../app",
            "worker.js",
        ] {
            let config = config(json!([entry(json!({ "image": image }))]));
            let error = validate(&config, &["worker.js", "wrangler.json"]).unwrap_err();
            assert!(error.contains("Dockerfile"), "{image}: {error}");
        }
        for image in [
            "",
            "Upper/app",
            "app:",
            "app:-x",
            "a//b",
            "app@sha256:xyz",
            "bad host.io/app",
        ] {
            let config = config(json!([entry(json!({ "image": image }))]));
            let error = validate(&config, &[]).unwrap_err();
            assert!(
                error.contains("not a registry image reference"),
                "{image:?}: {error}"
            );
        }
    }

    /// The rules the Alchemy provider checks at plan time too
    /// (`packages/alchemy/test/unit/containers.test.ts` reads the same
    /// table), so a plan and a Commit refuse the same things.
    #[test]
    fn matches_the_providers_rule_table() {
        let rules: Value =
            serde_json::from_str(include_str!("../../tests/fixtures/container-rules.json"))
                .unwrap();
        for (name, memory) in rules["instanceTypes"].as_object().unwrap() {
            assert_eq!(instance_memory_mb(name), memory.as_u64(), "{name}");
            let config = config(json!([entry(json!({ "instance_type": name }))]));
            assert_eq!(validate(&config, &[]), Ok(()), "{name}");
        }
        for name in rules["unknownInstanceTypes"].as_array().unwrap() {
            let config = config(json!([entry(json!({ "instance_type": name }))]));
            let error = validate(&config, &[]).unwrap_err();
            assert!(error.contains("not an instance type"), "{name}: {error}");
        }
        for (key, accepted) in [("accepted", true), ("refused", false)] {
            for max in rules["maxInstances"][key].as_array().unwrap() {
                let config = config(json!([entry(json!({ "max_instances": max }))]));
                assert_eq!(validate(&config, &[]).is_ok(), accepted, "{max}");
            }
        }
        for case in rules["images"].as_array().unwrap() {
            let image = &case["image"];
            let files: Vec<&str> = case["files"]
                .as_array()
                .unwrap()
                .iter()
                .map(|file| file.as_str().unwrap())
                .collect();
            let result = validate(&config(json!([entry(json!({ "image": image }))])), &files);
            // Only the provider refuses Cloudflare's registry.
            match case["refusal"].as_str() {
                None | Some("cloudflare") => assert_eq!(result, Ok(()), "{case}"),
                Some("file") => assert!(result.unwrap_err().contains("Dockerfile"), "{case}"),
                Some("reference") => assert!(
                    result
                        .unwrap_err()
                        .contains("not a registry image reference"),
                    "{case}"
                ),
                Some(other) => panic!("unknown refusal {other}"),
            }
        }
    }

    #[test]
    fn refuses_what_celld_would_not_run() {
        for (containers, needle) in [
            (json!({}), "must be an array"),
            (
                json!([entry(json!({ "name": "box" }))]),
                "not a container setting",
            ),
            (
                json!([entry(json!({ "instance_type": "huge" }))]),
                "not an instance type",
            ),
            (
                json!([entry(json!({ "max_instances": -1 }))]),
                "non-negative integer",
            ),
            (json!([entry(json!({ "runtime": "" }))]), "OCI runtime"),
            (
                json!([entry(json!({ "class_name": "Missing" }))]),
                "not a Durable Object class",
            ),
            (
                json!([entry(json!({ "class_name": "Theirs" }))]),
                "not a Durable Object class",
            ),
            (
                json!([entry(json!({ "class_name": "Plain" }))]),
                "SQLite-backed",
            ),
            (json!([entry(json!({})), entry(json!({}))]), "twice"),
        ] {
            let error = validate(&config(containers.clone()), &[]).unwrap_err();
            assert!(error.contains(needle), "{containers}: {error}");
        }
    }
}
