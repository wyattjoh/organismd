//! An App as the API receives it, and the rules its fields must follow.

use std::collections::BTreeMap;

use serde::{Deserialize, Deserializer, Serialize};

use crate::{celld, config};

/// celld's script-name limit; the App name doubles as its Prefix and its
/// Primary Worker's script name.
const MAX_NAME_BYTES: usize = 63;
const MAX_OWNER_BYTES: usize = 512;

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct App {
    pub name: String,
    /// An opaque tag naming whoever created the App, such as an Alchemy
    /// resource, so a creator whose create response was lost can recognize
    /// the App as its own. Set on create, and changed only by a takeover.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub owner: Option<String>,
    /// The App's Node's memory limit, which sets celld's `CELLD_MAX_RSS_MB`.
    /// Unset gives the App an even share of the host budget left over after
    /// explicit limits.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub memory_mb: Option<u64>,
    /// The App's Node's placement weight, which sets celld's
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
    /// The Service names of the App's Worker Services, `svc:<name>` each,
    /// beside the App's own: a request to one reaches the Worker its router
    /// sends that name to. Each is unique across the Organism's Apps and
    /// their Worker Services; on an Organism without Tailscale they only
    /// reserve the names.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub worker_services: Vec<String>,
    /// The App's public endpoint, through the Organism's Cloudflare Tunnel.
    /// Unset gives the App none; refused when the Organism has no `public`
    /// config.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub public: Option<AppPublic>,
}

/// An App's public endpoint settings.
#[derive(Clone, Debug, Default, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct AppPublic {
    /// The App's public hostname, one label under one of the Organism's
    /// `public.domains`. Unset means `<app>.<first domain>`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub hostname: Option<String>,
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
    #[serde(default, deserialize_with = "present")]
    pub memory_mb: Option<Option<u64>>,
    #[serde(default, deserialize_with = "present")]
    pub placement_weight: Option<Option<u64>>,
    #[serde(default)]
    pub env: Option<BTreeMap<String, String>>,
    /// `null` returns the App's service to the daemon's default tags.
    #[serde(default, deserialize_with = "present")]
    pub tailscale: Option<Option<AppTailscale>>,
    /// `null` removes the App's public endpoint.
    #[serde(default, deserialize_with = "present")]
    pub public: Option<Option<AppPublic>>,
    #[serde(default)]
    pub worker_services: Option<Vec<String>>,
    /// The App's owner. One other than its own takes the App over, which
    /// needs `adopt`, a held Stack lease, and no other change.
    #[serde(default)]
    pub owner: Option<String>,
    /// Takes the App over for `owner` from whoever owns it now.
    #[serde(default)]
    pub adopt: bool,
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
    /// Whether the change sets anything but the owner.
    pub fn changes_settings(&self) -> bool {
        self.memory_mb.is_some()
            || self.placement_weight.is_some()
            || self.env.is_some()
            || self.tailscale.is_some()
            || self.public.is_some()
            || self.worker_services.is_some()
    }

    /// The App as it is once this change applies, not yet validated. The
    /// owner changes only through a takeover.
    pub fn apply(self, app: &App) -> App {
        App {
            name: app.name.clone(),
            memory_mb: self.memory_mb.unwrap_or(app.memory_mb),
            placement_weight: self.placement_weight.unwrap_or(app.placement_weight),
            env: self.env.unwrap_or_else(|| app.env.clone()),
            tailscale: self.tailscale.unwrap_or_else(|| app.tailscale.clone()),
            public: self.public.unwrap_or_else(|| app.public.clone()),
            worker_services: (self.worker_services).unwrap_or_else(|| app.worker_services.clone()),
            owner: app.owner.clone(),
        }
    }
}

impl App {
    /// Validates the App, deduplicates its service tags and normalizes its
    /// public hostname. Whether the hostname is under one of the
    /// Organism's domains is the supervisor's to check.
    pub fn validated(mut self) -> Result<Self, String> {
        validate_name(&self.name)?;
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
            config::check_tags("tailscale.tags", &tailscale.tags)?;
            let mut tags = Vec::with_capacity(tailscale.tags.len());
            for tag in tailscale.tags.drain(..) {
                if !tags.contains(&tag) {
                    tags.push(tag);
                }
            }
            tailscale.tags = tags;
        }
        if let Some(hostname) = self.public.as_mut().and_then(|p| p.hostname.as_mut()) {
            *hostname = config::dns_name(hostname)
                .ok_or_else(|| format!("public.hostname: {hostname:?} is not a valid DNS name"))?;
        }
        for (index, label) in self.worker_services.iter().enumerate() {
            let refused = |why: String| Err(format!("workerServices[{index}]: {why}"));
            if validate_name(label).is_err() {
                return refused(format!(
                    "{label:?} is not a valid Service name; use 1 to {MAX_NAME_BYTES} lowercase letters, digits, or dashes, starting and ending with a letter or digit"
                ));
            }
            if *label == self.name {
                return refused(format!(
                    "{label} is the App's own name, which its own Service already has"
                ));
            }
            if self.worker_services[..index].contains(label) {
                return refused(format!("{label} is listed twice"));
            }
        }
        Ok(self)
    }

    /// The labels of the App's Services, `svc:<label>` each: its own, then
    /// its Worker Services'.
    pub fn service_labels(&self) -> impl Iterator<Item = &str> {
        std::iter::once(self.name.as_str()).chain(self.worker_services.iter().map(String::as_str))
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

#[cfg(test)]
mod tests {
    use super::*;

    fn app(name: &str) -> App {
        App {
            name: name.to_string(),
            memory_mb: None,
            placement_weight: None,
            env: BTreeMap::new(),
            tailscale: None,
            public: None,
            worker_services: Vec::new(),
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
            assert!(app.validated().is_err(), "{key}");
        }
        let app = App {
            env: BTreeMap::from([
                ("RUST_LOG".to_string(), "debug".to_string()),
                ("OTEL_SERVICE_NAME".to_string(), "shop-api".to_string()),
                ("CELLD_IDLE_EVICT_S".to_string(), "30".to_string()),
            ]),
            ..app("shop")
        };
        assert!(app.validated().is_ok());
    }

    #[test]
    fn a_patch_replaces_only_what_it_names() {
        let base = App {
            memory_mb: Some(256),
            env: BTreeMap::from([("A".to_string(), "1".to_string())]),
            ..app("shop")
        };
        let patch: Patch =
            serde_json::from_str(r#"{ "memoryMb": null, "placementWeight": 3 }"#).unwrap();
        let changed = patch.apply(&base);
        assert_eq!(changed.memory_mb, None);
        assert_eq!(changed.placement_weight, Some(3));
        assert_eq!(changed.env, base.env);
        assert!(serde_json::from_str::<Patch>(r#"{ "name": "other" }"#).is_err());
        assert!(serde_json::from_str::<Patch>(r#"{ "nodes": 2 }"#).is_err());
        assert!(serde_json::from_str::<Patch>(r#"{ "hosts": ["shop.test"] }"#).is_err());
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
            .validated()
            .unwrap();
        assert_eq!(app.tailscale.unwrap().tags, ["tag:shop", "tag:web-1"]);
        for (tags, named) in [
            (&["shop"][..], "\"shop\""),
            (&["tag:shop", "tag:"], "\"tag:\""),
            (&["tag:1shop"], "\"tag:1shop\""),
            (&["tag:a_b"], "\"tag:a_b\""),
            (&[], "at least one"),
        ] {
            let error = tagged(tags).validated().unwrap_err();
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

    #[test]
    fn normalizes_the_public_hostname() {
        let public = |hostname: &str| App {
            public: Some(AppPublic {
                hostname: Some(hostname.to_string()),
            }),
            ..app("shop")
        };
        let app = public("Store.Example.com.").validated().unwrap();
        assert_eq!(
            app.public.unwrap().hostname.as_deref(),
            Some("store.example.com")
        );
        for hostname in [
            "",
            "store..example.com",
            "store_1.example.com",
            "-a.example.com",
        ] {
            let error = public(hostname).validated().unwrap_err();
            assert!(error.starts_with("public.hostname: "), "{error}");
        }
    }

    #[test]
    fn a_patch_sets_and_clears_the_public_endpoint() {
        let base = app("shop");
        let patch: Patch =
            serde_json::from_str(r#"{ "public": { "hostname": "store.example.com" } }"#).unwrap();
        let public = patch.apply(&base);
        assert_eq!(
            public.public.as_ref().unwrap().hostname.as_deref(),
            Some("store.example.com")
        );
        let kept = serde_json::from_str::<Patch>("{}").unwrap().apply(&public);
        assert_eq!(kept.public, public.public);
        let defaulted = serde_json::from_str::<Patch>(r#"{ "public": {} }"#)
            .unwrap()
            .apply(&public);
        assert_eq!(defaulted.public, Some(AppPublic::default()));
        let cleared = serde_json::from_str::<Patch>(r#"{ "public": null }"#)
            .unwrap()
            .apply(&public);
        assert_eq!(cleared.public, None);
        assert!(serde_json::from_str::<Patch>(r#"{ "public": { "host": "a.b" } }"#).is_err());
    }

    #[test]
    fn a_record_without_public_round_trips_unchanged() {
        let json = r#"{"name":"shop","memoryMb":256}"#;
        let app: App = serde_json::from_str(json).unwrap();
        assert_eq!(app.public, None);
        assert_eq!(serde_json::to_string(&app).unwrap(), json);
        let json = r#"{"name":"shop","public":{}}"#;
        let app: App = serde_json::from_str(json).unwrap();
        assert_eq!(serde_json::to_string(&app).unwrap(), json);
    }

    #[test]
    fn checks_worker_services() {
        let named = |labels: &[&str]| App {
            worker_services: labels.iter().map(|label| label.to_string()).collect(),
            ..app("shop")
        };
        assert!(named(&["greeter", "admin"]).validated().is_ok());
        for (labels, named_in_error) in [
            (&["Greeter"][..], "\"Greeter\""),
            (&["shop"], "own name"),
            (&["greeter", "greeter"], "twice"),
            (&["a_b"], "\"a_b\""),
        ] {
            let error = named(labels).validated().unwrap_err();
            assert!(error.contains(named_in_error), "{labels:?}: {error}");
        }
        let patch: Patch = serde_json::from_str(r#"{ "workerServices": ["greeter"] }"#).unwrap();
        let changed = patch.apply(&app("shop"));
        assert_eq!(changed.worker_services, ["greeter"]);
        assert_eq!(
            changed.service_labels().collect::<Vec<_>>(),
            ["shop", "greeter"]
        );
        let kept = serde_json::from_str::<Patch>("{}").unwrap().apply(&changed);
        assert_eq!(kept.worker_services, ["greeter"]);
    }
}
