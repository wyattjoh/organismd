//! An App as the API receives it, and the rules its fields must follow.

use std::collections::BTreeMap;

use serde::{Deserialize, Deserializer, Serialize};

use crate::{celld, config};

/// celld's script-name limit; the App name doubles as its Prefix and its
/// Primary Worker's script name.
const MAX_NAME_BYTES: usize = 63;
const MAX_HOST_BYTES: usize = 253;
/// The most Nodes one App may run on this host.
const MAX_NODES: usize = 16;
const MAX_OWNER_BYTES: usize = 512;

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct App {
    pub name: String,
    pub hosts: Vec<String>,
    /// How many Nodes the App's Fleet runs.
    #[serde(default = "default_nodes")]
    pub nodes: usize,
    /// An opaque tag naming whoever created the App, such as an Alchemy
    /// resource, so a creator whose create response was lost can recognize
    /// the App as its own. Set on create only.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub owner: Option<String>,
    /// Each Node's memory limit, which sets celld's `CELLD_MAX_RSS_MB`.
    /// Unset gives the App an even share of the host budget left over after
    /// explicit limits.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub memory_mb: Option<u64>,
    /// Each Node's placement weight, which sets celld's
    /// `CELLD_PLACEMENT_WEIGHT`. Unset shares out the host budget like
    /// `memory_mb`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub placement_weight: Option<u64>,
    /// Extra environment for the App's Nodes, such as celld tuning, OTEL, or
    /// `RUST_LOG`. Keys organism controls are refused.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub env: BTreeMap<String, String>,
    /// The App's Tailscale Service settings. Unset gives its service the
    /// daemon's default service tags; refused when the Organism has no
    /// Tailscale.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tailscale: Option<AppTailscale>,
}

/// An App's own Tailscale Service settings.
#[derive(Clone, Debug, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct AppTailscale {
    /// The tags the App's service carries in place of the daemon's
    /// `serviceTags`.
    pub tags: Vec<String>,
}

/// The Alchemy stack and stage whose deploys manage an App, recorded when a
/// create presents their Stack lease. Only a request presenting that same
/// stack and stage's lease may change the App under a lease; operators, who
/// present none, still can.
#[derive(Clone, Debug, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct ManagedBy {
    pub stack: String,
    pub stage: String,
}

/// A change to a running App: every field present replaces the App's own,
/// and a `null` limit clears it. The name never changes.
#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct Patch {
    #[serde(default)]
    pub hosts: Option<Vec<String>>,
    #[serde(default)]
    pub nodes: Option<usize>,
    #[serde(default, deserialize_with = "present")]
    pub memory_mb: Option<Option<u64>>,
    #[serde(default, deserialize_with = "present")]
    pub placement_weight: Option<Option<u64>>,
    #[serde(default)]
    pub env: Option<BTreeMap<String, String>>,
    /// `null` returns the App's service to the daemon's default tags.
    #[serde(default, deserialize_with = "present")]
    pub tailscale: Option<Option<AppTailscale>>,
}

/// Tells a field set to `null` (`Some(None)`) from an absent one (`None`).
fn present<'de, D, T>(deserializer: D) -> Result<Option<Option<T>>, D::Error>
where
    D: Deserializer<'de>,
    T: Deserialize<'de>,
{
    Option::deserialize(deserializer).map(Some)
}

impl Patch {
    /// The App as it is once this change applies, not yet validated.
    pub fn apply(self, app: &App) -> App {
        App {
            name: app.name.clone(),
            hosts: self.hosts.unwrap_or_else(|| app.hosts.clone()),
            nodes: self.nodes.unwrap_or(app.nodes),
            memory_mb: self.memory_mb.unwrap_or(app.memory_mb),
            placement_weight: self.placement_weight.unwrap_or(app.placement_weight),
            env: self.env.unwrap_or_else(|| app.env.clone()),
            tailscale: self.tailscale.unwrap_or_else(|| app.tailscale.clone()),
            owner: app.owner.clone(),
        }
    }
}

fn default_nodes() -> usize {
    1
}

impl App {
    /// Validates the App and normalizes its Hosts to lowercase, deduplicated.
    /// Without `hosts_required`, as on an Organism whose tailnet node routes
    /// each App's service name to it, an App may declare no Host.
    pub fn validated(mut self, hosts_required: bool) -> Result<Self, String> {
        validate_name(&self.name)?;
        if !(1..=MAX_NODES).contains(&self.nodes) {
            return Err(format!("nodes: must be between 1 and {MAX_NODES}"));
        }
        if self
            .owner
            .as_ref()
            .is_some_and(|owner| owner.is_empty() || owner.len() > MAX_OWNER_BYTES)
        {
            return Err(format!("owner: must be 1 to {MAX_OWNER_BYTES} bytes"));
        }
        if self.memory_mb == Some(0) {
            return Err("memoryMb: must be greater than 0".to_string());
        }
        if self.placement_weight == Some(0) {
            return Err("placementWeight: must be greater than 0".to_string());
        }
        for (key, value) in &self.env {
            validate_env(key, value)?;
        }
        if let Some(tailscale) = &mut self.tailscale {
            validate_tags(&tailscale.tags)?;
            let mut tags = Vec::with_capacity(tailscale.tags.len());
            for tag in tailscale.tags.drain(..) {
                if !tags.contains(&tag) {
                    tags.push(tag);
                }
            }
            tailscale.tags = tags;
        }
        if hosts_required && self.hosts.is_empty() {
            return Err("hosts: an App must declare at least one Host".to_string());
        }
        let mut hosts = Vec::with_capacity(self.hosts.len());
        for host in self.hosts {
            let host = host.to_ascii_lowercase();
            validate_host(&host)?;
            if !hosts.contains(&host) {
                hosts.push(host);
            }
        }
        self.hosts = hosts;
        Ok(self)
    }
}

/// celld's script-name rules (`deploy.rs` `valid_script_name`): 1 to 63
/// bytes of `[a-z0-9-]`, starting and ending with a letter or digit. `_`
/// is never valid, which keeps `_organism/` free of App Prefixes.
pub fn validate_name(name: &str) -> Result<(), String> {
    let alphanumeric = |byte: u8| byte.is_ascii_lowercase() || byte.is_ascii_digit();
    let bytes = name.as_bytes();
    let valid = !bytes.is_empty()
        && bytes.len() <= MAX_NAME_BYTES
        && bytes.first().copied().is_some_and(alphanumeric)
        && bytes.last().copied().is_some_and(alphanumeric)
        && bytes.iter().all(|&byte| alphanumeric(byte) || byte == b'-');
    if valid {
        Ok(())
    } else {
        Err(format!(
            "name: {name:?} is not a valid App name; use 1 to {MAX_NAME_BYTES} lowercase letters, digits, or dashes, starting and ending with a letter or digit"
        ))
    }
}

/// A variable a Node's process can carry, and not one organism controls.
fn validate_env(key: &str, value: &str) -> Result<(), String> {
    if key.is_empty() || key.contains(['=', '\0']) || value.contains('\0') {
        return Err(format!("env: {key:?} is not a valid environment variable"));
    }
    if celld::controlled_env(key) {
        return Err(format!(
            "env: {key} is controlled by organism and can't be set per App"
        ));
    }
    Ok(())
}

/// Service tags as Tailscale names them, `tag:name`, at least one.
fn validate_tags(tags: &[String]) -> Result<(), String> {
    if tags.is_empty() {
        return Err("tailscale.tags: must name at least one tag".to_string());
    }
    if let Some(tag) = tags.iter().find(|tag| !config::valid_tag(tag)) {
        return Err(format!(
            "tailscale.tags: {tag:?} is not a tag; use the form tag:name"
        ));
    }
    Ok(())
}

/// A hostname, optionally with a port, as it appears in a Host header.
fn validate_host(host: &str) -> Result<(), String> {
    let invalid = || format!("hosts: {host:?} is not a valid Host");
    let (name, port) = match host.rsplit_once(':') {
        Some((name, port)) => (name, Some(port)),
        None => (host, None),
    };
    if port.is_some_and(|port| !matches!(port.parse::<u16>(), Ok(port) if port != 0)) {
        return Err(invalid());
    }
    let label_ok = |label: &str| {
        !label.is_empty()
            && label.len() <= 63
            && !label.starts_with('-')
            && !label.ends_with('-')
            && label
                .bytes()
                .all(|byte| byte.is_ascii_lowercase() || byte.is_ascii_digit() || byte == b'-')
    };
    if name.is_empty() || name.len() > MAX_HOST_BYTES || !name.split('.').all(label_ok) {
        return Err(invalid());
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn app(name: &str) -> App {
        App {
            name: name.to_string(),
            hosts: vec!["shop.test".to_string()],
            nodes: 1,
            memory_mb: None,
            placement_weight: None,
            env: BTreeMap::new(),
            tailscale: None,
            owner: None,
        }
    }

    #[test]
    fn follows_celld_script_name_rules() {
        for name in ["a", "shop", "shop-2", "0x", &"a".repeat(63)] {
            assert!(validate_name(name).is_ok(), "{name}");
        }
        for name in [
            "",
            "-a",
            "a-",
            "Shop",
            "a_b",
            "_organism",
            "a.b",
            &"a".repeat(64),
        ] {
            assert!(validate_name(name).is_err(), "{name}");
        }
    }

    #[test]
    fn normalizes_hosts() {
        let app = App {
            name: "shop".to_string(),
            nodes: 1,
            owner: None,
            hosts: vec![
                "Shop.Example".into(),
                "shop.example".into(),
                "localhost:8080".into(),
            ],
            ..app("shop")
        }
        .validated(true)
        .unwrap();
        assert_eq!(app.hosts, ["shop.example", "localhost:8080"]);
    }

    #[test]
    fn rejects_bad_hosts() {
        for host in ["", "a..b", "-a.b", "a b", "a/b", "a:0", "a:x", "http://a"] {
            let app = App {
                name: "shop".to_string(),
                hosts: vec![host.to_string()],
                ..app("shop")
            };
            assert!(app.validated(true).is_err(), "{host}");
        }
    }

    #[test]
    fn bounds_the_node_count() {
        let app = |nodes| App {
            nodes,
            ..app("shop")
        };
        assert!(app(1).validated(true).is_ok());
        assert!(app(MAX_NODES).validated(true).is_ok());
        assert!(app(0).validated(true).is_err());
        assert!(app(MAX_NODES + 1).validated(true).is_err());
    }

    #[test]
    fn refuses_env_keys_organism_controls() {
        for key in [
            "CELLD_BUCKET",
            "CELLD_MAX_RSS_MB",
            "CELLD_PLACEMENT_WEIGHT",
            "CELLD_WATCH",
            "CELLD_NODE",
            "AWS_SECRET_ACCESS_KEY",
            "AWS_PROFILE",
            "DOCKER_HOST",
            "CELLD_CONTAINER_RUNTIME",
            "CELLD_CONTAINER_DNS",
            "",
            "A=B",
        ] {
            let app = App {
                env: BTreeMap::from([(key.to_string(), "1".to_string())]),
                ..app("shop")
            };
            assert!(app.validated(true).is_err(), "{key}");
        }
        let app = App {
            env: BTreeMap::from([
                ("RUST_LOG".to_string(), "debug".to_string()),
                ("OTEL_SERVICE_NAME".to_string(), "shop-api".to_string()),
                ("CELLD_IDLE_EVICT_S".to_string(), "30".to_string()),
            ]),
            ..app("shop")
        };
        assert!(app.validated(true).is_ok());
    }

    #[test]
    fn needs_a_host_only_when_told_to() {
        let hostless = || App {
            hosts: Vec::new(),
            ..app("shop")
        };
        assert!(hostless().validated(true).is_err());
        assert!(hostless().validated(false).unwrap().hosts.is_empty());
    }

    #[test]
    fn a_patch_replaces_only_what_it_names() {
        let base = App {
            memory_mb: Some(256),
            env: BTreeMap::from([("A".to_string(), "1".to_string())]),
            ..app("shop")
        };
        let patch: Patch =
            serde_json::from_str(r#"{ "nodes": 2, "memoryMb": null, "placementWeight": 3 }"#)
                .unwrap();
        let changed = patch.apply(&base);
        assert_eq!(changed.nodes, 2);
        assert_eq!(changed.memory_mb, None);
        assert_eq!(changed.placement_weight, Some(3));
        assert_eq!(changed.env, base.env);
        assert_eq!(changed.hosts, base.hosts);
        assert!(serde_json::from_str::<Patch>(r#"{ "name": "other" }"#).is_err());
    }

    #[test]
    fn checks_service_tags() {
        let tagged = |tags: &[&str]| App {
            tailscale: Some(AppTailscale {
                tags: tags.iter().map(|tag| tag.to_string()).collect(),
            }),
            ..app("shop")
        };
        let app = tagged(&["tag:shop", "tag:web-1", "tag:shop"])
            .validated(true)
            .unwrap();
        assert_eq!(app.tailscale.unwrap().tags, ["tag:shop", "tag:web-1"]);
        for (tags, named) in [
            (&["shop"][..], "\"shop\""),
            (&["tag:shop", "tag:"], "\"tag:\""),
            (&["tag:1shop"], "\"tag:1shop\""),
            (&["tag:a_b"], "\"tag:a_b\""),
            (&[], "at least one"),
        ] {
            let error = tagged(tags).validated(true).unwrap_err();
            assert!(error.contains(named), "{tags:?}: {error}");
        }
    }

    #[test]
    fn a_patch_sets_and_clears_service_tags() {
        let base = app("shop");
        let patch: Patch =
            serde_json::from_str(r#"{ "tailscale": { "tags": ["tag:shop"] } }"#).unwrap();
        let tagged = patch.apply(&base);
        assert_eq!(tagged.tailscale.as_ref().unwrap().tags, ["tag:shop"]);
        let kept = serde_json::from_str::<Patch>("{}").unwrap().apply(&tagged);
        assert_eq!(kept.tailscale, tagged.tailscale);
        let cleared = serde_json::from_str::<Patch>(r#"{ "tailscale": null }"#)
            .unwrap()
            .apply(&tagged);
        assert_eq!(cleared.tailscale, None);
    }
}
