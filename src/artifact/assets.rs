//! An Artifact's static assets. The Artifact carries only a manifest: each
//! asset's path, SHA-256 digest and size. The bodies are staged beforehand,
//! content-addressed under `_organism/artifacts/assets/`, and a Commit writes
//! them into the project's asset directory, from which the daemon serves them
//! out of the App's Prefix.
//!
//! The limits and path rules mirror the daemon's Commit checks, so an Artifact that
//! stages also deploys.

use std::collections::HashSet;

use serde::{Deserialize, Serialize};
use serde_json::Value;

/// Where staged asset bodies live in the bucket.
const ASSETS_PREFIX: &str = "_organism/artifacts/assets";

/// The project directory a Commit writes the assets into, which the
/// generated `assets.directory` names.
pub const DIRECTORY: &str = "assets";

/// organismd's limits for one Deployment.
pub const MAX_FILES: usize = 20_000;
pub const MAX_FILE_BYTES: u64 = 25 * 1024 * 1024;
pub const MAX_TOTAL_BYTES: u64 = 1024 * 1024 * 1024;
pub(crate) const MAX_DIRECTIVE_BYTES: u64 = 100 * 1024;
const MAX_PATH_BYTES: usize = 1023;

#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) enum Directive {
    Headers,
    Redirects,
}

impl Directive {
    pub(crate) fn from_path(path: &str) -> Option<Self> {
        match path {
            "_headers" => Some(Self::Headers),
            "_redirects" => Some(Self::Redirects),
            _ => None,
        }
    }

    pub(crate) fn config_key(self) -> &'static str {
        match self {
            Self::Headers => "headers",
            Self::Redirects => "redirects",
        }
    }
}

/// Verified root directive text, keyed by directive, for one Worker.
pub(crate) type Directives = std::collections::BTreeMap<Directive, String>;

/// The `assets` keys an Artifact may set; organismd sets `directory` itself.
const CONFIG_KEYS: &[&str] = &[
    "binding",
    "html_handling",
    "not_found_handling",
    "run_worker_first",
];

/// One asset file: its path inside the asset directory, without a leading
/// `/`, and its body's digest and size.
#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct Asset {
    pub path: String,
    pub sha256: String,
    pub size: u64,
}

/// The bucket key the asset body with this digest is staged under.
pub fn key(sha256: &str) -> String {
    format!("{ASSETS_PREFIX}/{sha256}")
}

/// Whether `digest` is a lowercase hex SHA-256, so it is safe in a key.
pub fn valid_digest(digest: &str) -> bool {
    crate::token::is_sha256_hex(digest)
}

/// Checks the manifest and the `assets` config against organismd's limits and
/// rules. Assets need `config.assets`; `config.assets` alone deploys an
/// empty asset directory.
pub fn validate(assets: &[Asset], config: Option<&Value>) -> Result<(), String> {
    match config {
        None if !assets.is_empty() => {
            return Err("assets: an Artifact with assets needs config.assets".to_string());
        }
        None => return Ok(()),
        Some(Value::Object(config)) => {
            if let Some(key) = config
                .keys()
                .find(|key| !CONFIG_KEYS.contains(&key.as_str()))
            {
                return Err(if key == "directory" {
                    "config.assets.directory: organismd sets this key itself".to_string()
                } else {
                    format!("config.assets.{key}: organismd does not support this key")
                });
            }
        }
        Some(_) => return Err("config.assets: must be an object".to_string()),
    }
    if assets.len() > MAX_FILES {
        return Err(format!("assets: more than {MAX_FILES} files"));
    }
    let mut paths = HashSet::new();
    let mut total = 0_u64;
    for (index, asset) in assets.iter().enumerate() {
        let field = format!("assets[{index}]");
        validate_path(&asset.path).map_err(|error| format!("{field}.path: {error}"))?;
        if !paths.insert(asset.path.as_str()) {
            return Err(format!("{field}.path: {:?} is used twice", asset.path));
        }
        if !valid_digest(&asset.sha256) {
            return Err(format!("{field}.sha256: not a lowercase hex SHA-256"));
        }
        let limit = if Directive::from_path(&asset.path).is_some() {
            MAX_DIRECTIVE_BYTES
        } else {
            MAX_FILE_BYTES
        };
        if asset.size > limit {
            return Err(format!(
                "{field}: {} is larger than {} KiB",
                asset.path,
                limit / 1024
            ));
        }
        total += asset.size;
    }
    if total > MAX_TOTAL_BYTES {
        return Err("assets: more than 1 GiB in total".to_string());
    }
    // A path can't be both a file and a directory.
    for path in &paths {
        let mut prefix = *path;
        while let Some((parent, _)) = prefix.rsplit_once('/') {
            if paths.contains(parent) {
                return Err(format!(
                    "assets: {parent:?} is a file but {path:?} is inside it"
                ));
            }
            prefix = parent;
        }
    }
    Ok(())
}

/// A relative path organismd deploys: plain components, none of them `.` or
/// `..`, and not one of the root names organismd refuses.
fn validate_path(path: &str) -> Result<(), String> {
    if path.len() > MAX_PATH_BYTES {
        return Err(format!("longer than {MAX_PATH_BYTES} bytes"));
    }
    let component_ok = |component: &str| {
        !component.is_empty()
            && component != "."
            && component != ".."
            && !component.contains(['\\', '\0'])
    };
    if !path.split('/').all(component_ok) {
        return Err(format!(
            "{path:?} must be a relative path without empty, '.' or '..' components"
        ));
    }
    let root = path.split('/').next().unwrap_or_default();
    if root == "_worker.js" || path == ".assetsignore" {
        return Err(format!("organismd refuses {root:?} in an asset directory"));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn asset(path: &str, size: u64) -> Asset {
        Asset {
            path: path.to_string(),
            sha256: "a".repeat(64),
            size,
        }
    }

    #[test]
    fn accepts_a_site() {
        let config = json!({ "binding": "ASSETS", "not_found_handling": "404-page" });
        let assets = [
            asset("index.html", 10),
            asset("css/app.css", 10),
            asset("_headers", 10),
        ];
        assert!(validate(&assets, Some(&config)).is_ok());
        assert!(validate(&[], Some(&config)).is_ok());
        assert!(validate(&[], None).is_ok());
    }

    #[test]
    fn refuses_what_organismd_refuses() {
        let config = json!({});
        for assets in [
            vec![asset("../index.html", 1)],
            vec![asset("/index.html", 1)],
            vec![asset("a//b", 1)],
            vec![asset("a/./b", 1)],
            vec![asset("a\\b", 1)],
            vec![asset("_worker.js", 1)],
            vec![asset("_worker.js/index.js", 1)],
            vec![asset(".assetsignore", 1)],
            vec![asset("a", 1), asset("a", 1)],
            vec![asset("a", 1), asset("a/b", 1)],
            vec![asset("big.bin", MAX_FILE_BYTES + 1)],
            vec![asset("_redirects", MAX_DIRECTIVE_BYTES + 1)],
            vec![asset(&"x".repeat(MAX_PATH_BYTES + 1), 1)],
        ] {
            assert!(validate(&assets, Some(&config)).is_err(), "{assets:?}");
        }
        let mut bad_digest = asset("a", 1);
        bad_digest.sha256 = "A".repeat(64);
        assert!(validate(&[bad_digest], Some(&config)).is_err());
        let total: Vec<_> = (0..41)
            .map(|index| asset(&format!("{index}.bin"), MAX_FILE_BYTES))
            .collect();
        assert!(validate(&total, Some(&config)).is_err());

        assert!(validate(&[asset("a", 1)], None).is_err());
        assert!(validate(&[], Some(&json!({ "directory": "public" }))).is_err());
        assert!(validate(&[], Some(&json!({ "serve_directly": true }))).is_err());
        assert!(validate(&[], Some(&json!("public"))).is_err());
    }
}
