//! The limits on the size of a staged Artifact (ADR 0027).
//!
//! They bound what one Artifact costs organismd, so they apply only as it is
//! staged. A stored Artifact is never held to them, which is why
//! [`Artifact::validate`] doesn't check them: an App that committed one over
//! a limit still restores, restarts and Rolls.

use std::collections::HashSet;

use serde::Deserialize;
use serde_json::Value;
use serde_json::value::RawValue;

use super::Artifact;

const MAX_CONFIG_BYTES: usize = 1024 * 1024;
const MAX_D1_DATABASES: usize = 32;
const MAX_D1_MIGRATIONS: usize = 1000;
const MAX_WASM_MODULES: usize = 64;
const MAX_CLASSES: usize = 256;

/// An Artifact's JSON with only its `config` told apart, and not decoded.
#[derive(Deserialize)]
struct Outline<'a> {
    #[serde(borrow, default)]
    config: Option<&'a RawValue>,
}

/// Refuses an encoded Artifact whose `config` is over its limit. It comes
/// before the Artifact is decoded, since arbitrary JSON can take a hundred
/// times its text in memory. Malformed fields are left to that decoding.
pub fn check_encoded(artifact: &RawValue) -> Result<(), String> {
    // A struct also decodes from an array of its fields, which would hide
    // the config from the outline.
    if !artifact.get().starts_with('{') {
        return Err("an Artifact must be a JSON object".to_string());
    }
    let outline: Outline = serde_json::from_str(artifact.get()).map_err(|e| e.to_string())?;
    let bytes = outline.config.map_or(0, |config| config.get().len());
    if bytes > MAX_CONFIG_BYTES {
        return Err(format!(
            "config: an Artifact takes at most {MAX_CONFIG_BYTES} bytes of config, not {bytes}"
        ));
    }
    Ok(())
}

/// Refuses an Artifact to stage that declares more than a limit allows,
/// naming the field and the limit. It only counts, so it comes before every
/// other check.
pub fn check(artifact: &Artifact) -> Result<(), String> {
    let entries = |value: Option<&Value>| value.and_then(Value::as_array).map_or(0, Vec::len);
    at_most(
        artifact.wasm.len(),
        MAX_WASM_MODULES,
        "wasm",
        "wasm modules",
    )?;
    at_most(
        artifact.d1_migrations.len(),
        MAX_D1_MIGRATIONS,
        "d1Migrations",
        "D1 migrations",
    )?;
    at_most(
        entries(artifact.config.get("d1_databases")),
        MAX_D1_DATABASES,
        "config.d1_databases",
        "D1 databases",
    )?;
    at_most(
        class_count(artifact),
        MAX_CLASSES,
        "config.durable_objects.bindings",
        "Durable Object classes",
    )
}

/// The distinct classes the Artifact's Durable Object bindings name, its own
/// and other Workers'.
fn class_count(artifact: &Artifact) -> usize {
    let bindings = (artifact.config.get("durable_objects"))
        .and_then(|objects| objects.get("bindings"))
        .and_then(Value::as_array);
    let classes: HashSet<_> = (bindings.into_iter().flatten())
        .filter_map(|binding| {
            let script = binding.get("script_name").and_then(Value::as_str);
            Some((script, binding.get("class_name")?.as_str()?))
        })
        .collect();
    classes.len()
}

fn at_most(count: usize, limit: usize, field: &str, what: &str) -> Result<(), String> {
    if count > limit {
        return Err(format!(
            "{field}: an Artifact takes at most {limit} {what}, not {count}"
        ));
    }
    Ok(())
}
