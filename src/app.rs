//! An App as the API receives it, and the rules its fields must follow.

use std::collections::BTreeMap;

use serde::de::IgnoredAny;
use serde::{Deserialize, Deserializer, Serialize};

/// organismd's script-name limit; the App name doubles as its Prefix and its
/// primary Worker's script name.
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
    /// The App's Instance's memory limit, which sets workerd's memory limit.
    /// Unset gives the App an even share of the host budget left over after
    /// explicit limits.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub memory_mb: Option<u64>,
    /// Whether the App's requests are recorded (ADR 0036). Stored only when
    /// off, so an older organismd, which refuses fields it doesn't know,
    /// still reads any App that never turned it off.
    #[serde(default = "recorded", skip_serializing_if = "is_recorded")]
    pub record_requests: bool,
    /// Whether deleting the App is refused. It guards against accidents, so
    /// whoever may change the App may turn it off. Stored only when on, as
    /// `record_requests` is only when off.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub protect: bool,
    /// Above this many MB of storage use the App's view carries a warning;
    /// nothing is blocked. Stored only when set.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub storage_warn_at_mb: Option<u64>,
    /// Legacy Registry field only; it no longer participates in allocation.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub placement_weight: Option<u64>,
    /// Extra environment for the App's Instances, such as workerd tuning, OTEL, or
    /// `RUST_LOG`. Keys organism controls are refused.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub env: BTreeMap<String, String>,
    /// REGISTRY-COMPAT (ADR 0013): the legacy exposure fields below are read only from
    /// Registry records; remove them once every record has a per-Worker
    /// Commit.
    ///
    /// Legacy: the App's Tailscale Service tags, from a record written
    /// before each Worker's Commit entry said where it is exposed. The API
    /// never sets it; it exposes an App not yet Committed per Worker as it
    /// did ([`Self::service_labels`]), and that App's first such Commit
    /// clears it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tailscale: Option<AppTailscale>,
    /// Legacy, as `tailscale`: the Service names of the App's Worker
    /// Services, beside the App's own.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub worker_services: Vec<String>,
    /// Legacy, as `tailscale`: the App's public endpoint.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub public: Option<AppPublic>,
}

/// An App as `POST /apps` creates it: App-wide settings only. Where its
/// Workers are exposed is each Worker's own, in its Commit's `workers`.
#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct NewApp {
    pub name: String,
    #[serde(default)]
    pub owner: Option<String>,
    #[serde(default)]
    pub memory_mb: Option<u64>,
    #[serde(default)]
    pub record_requests: Option<bool>,
    #[serde(default)]
    pub protect: bool,
    #[serde(default)]
    pub storage_warn_at_mb: Option<u64>,
    #[serde(default)]
    placement_weight: Retired,
    #[serde(default)]
    pub env: BTreeMap<String, String>,
    #[serde(default)]
    tailscale: Retired,
    #[serde(default)]
    public: Retired,
    #[serde(default)]
    worker_services: Retired,
}

impl NewApp {
    /// The App it creates, refused when it sets an App-level exposure
    /// field. Not yet validated.
    pub fn into_app(self) -> Result<App, String> {
        refuse_retired(&self.tailscale, &self.public, &self.worker_services)?;
        refuse_weight(&self.placement_weight)?;
        Ok(App {
            name: self.name,
            owner: self.owner,
            memory_mb: self.memory_mb,
            record_requests: self.record_requests.unwrap_or(true),
            protect: self.protect,
            storage_warn_at_mb: self.storage_warn_at_mb,
            placement_weight: None,
            env: self.env,
            tailscale: None,
            worker_services: Vec::new(),
            public: None,
        })
    }
}

/// An App's requests are recorded unless it turns that off.
fn recorded() -> bool {
    true
}

fn is_recorded(record_requests: &bool) -> bool {
    *record_requests
}

/// A field the API no longer takes, read only to be refused by name: an
/// App-level exposure field, or a Commit's `artifacts`.
#[derive(Debug, Default)]
pub struct Retired(bool);

impl Retired {
    pub fn present(&self) -> bool {
        self.0
    }
}

impl<'de> Deserialize<'de> for Retired {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        IgnoredAny::deserialize(deserializer)?;
        Ok(Self(true))
    }
}

/// Refuses the App-level exposure fields a create or change sets.
fn refuse_retired(
    tailscale: &Retired,
    public: &Retired,
    worker_services: &Retired,
) -> Result<(), String> {
    let field = [
        ("tailscale", tailscale),
        ("public", public),
        ("workerServices", worker_services),
    ]
    .into_iter()
    .find_map(|(field, retired)| retired.present().then_some(field));
    match field {
        Some(field) => Err(format!(
            "{field}: an App's exposure is set per Worker by its Commit's `workers` (each Worker's `service` and `public`), not on the App"
        )),
        None => Ok(()),
    }
}

/// REGISTRY-COMPAT (ADR 0013): an App's legacy public endpoint settings.
#[derive(Clone, Debug, Default, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct AppPublic {
    /// The App's public hostname, one label under one of the Organism's
    /// `public.domains`. Unset means `<app>.<first domain>`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub hostname: Option<String>,
}

/// REGISTRY-COMPAT (ADR 0013): an App's legacy Tailscale Service settings.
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
#[derive(Debug, Default, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct Patch {
    #[serde(default, deserialize_with = "present")]
    pub memory_mb: Option<Option<u64>>,
    #[serde(default)]
    pub record_requests: Option<bool>,
    #[serde(default)]
    pub protect: Option<bool>,
    #[serde(default, deserialize_with = "present")]
    pub storage_warn_at_mb: Option<Option<u64>>,
    #[serde(default)]
    placement_weight: Retired,
    #[serde(default)]
    pub env: Option<BTreeMap<String, String>>,
    #[serde(default)]
    tailscale: Retired,
    #[serde(default)]
    public: Retired,
    #[serde(default)]
    worker_services: Retired,
    /// The App's owner. One other than its own takes the App over, which
    /// needs `adopt`, a held Stack lease, and no other change.
    #[serde(default)]
    pub owner: Option<String>,
    /// Takes the App over for `owner` from whoever owns it now.
    #[serde(default)]
    pub adopt: bool,
}

fn refuse_weight(field: &Retired) -> Result<(), String> {
    if field.present() {
        return Err("placementWeight: retired; workerd does not split CPU placement".into());
    }
    Ok(())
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
    /// Refuses a change setting an App-level exposure field.
    pub fn refused(&self) -> Result<(), String> {
        refuse_retired(&self.tailscale, &self.public, &self.worker_services)?;
        refuse_weight(&self.placement_weight)
    }

    /// Whether the change sets anything but the owner.
    pub fn changes_settings(&self) -> bool {
        self.memory_mb.is_some()
            || self.record_requests.is_some()
            || self.protect.is_some()
            || self.storage_warn_at_mb.is_some()
            || self.env.is_some()
    }

    /// Whether an App held after a failed import takes the change: it sets the
    /// memory limit, protection or both, and nothing else.
    pub fn fits_held(&self) -> bool {
        let Self {
            memory_mb,
            record_requests,
            protect,
            storage_warn_at_mb,
            env,
            owner,
            adopt,
            placement_weight: _,
            tailscale: _,
            public: _,
            worker_services: _,
        } = self;
        (memory_mb.is_some() || protect.is_some())
            && record_requests.is_none()
            && storage_warn_at_mb.is_none()
            && env.is_none()
            && owner.is_none()
            && !adopt
    }

    /// The App as it is once this change applies, validated. An `env` key
    /// organism refuses is refused only when the change's own `env` names
    /// it: a change without `env` keeps the App's, which a record written
    /// before the refusal can hold, with a warning for each such key, as
    /// [`App::restored`] does.
    pub fn applied(self, app: &App) -> Result<(App, Vec<String>), String> {
        let names_env = self.env.is_some();
        let changed = self.apply(app);
        if names_env {
            return changed.validated().map(|app| (app, Vec::new()));
        }
        changed.restored()
    }

    /// The App as it is once this change applies, not yet validated. The
    /// owner changes only through a takeover.
    pub fn apply(self, app: &App) -> App {
        App {
            name: app.name.clone(),
            memory_mb: self.memory_mb.unwrap_or(app.memory_mb),
            record_requests: self.record_requests.unwrap_or(app.record_requests),
            protect: self.protect.unwrap_or(app.protect),
            storage_warn_at_mb: self.storage_warn_at_mb.unwrap_or(app.storage_warn_at_mb),
            placement_weight: app.placement_weight,
            env: self.env.unwrap_or_else(|| app.env.clone()),
            tailscale: app.tailscale.clone(),
            public: app.public.clone(),
            worker_services: app.worker_services.clone(),
            owner: app.owner.clone(),
        }
    }
}

/// The settings a Worker Commit can apply alongside its Config. This is
/// deliberately narrower than PATCH: no takeover or legacy placement.
#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct CommitSettings {
    #[serde(default, deserialize_with = "present")]
    memory_mb: Option<Option<u64>>,
    #[serde(default)]
    record_requests: Option<bool>,
    #[serde(default)]
    env: Option<BTreeMap<String, String>>,
}

impl CommitSettings {
    /// Uses the same settings validation and clear/replace semantics as PATCH.
    pub fn applied(self, app: &App) -> Result<(App, Vec<String>), String> {
        Patch {
            memory_mb: self.memory_mb,
            record_requests: self.record_requests,
            env: self.env,
            ..Patch::default()
        }
        .applied(app)
    }
}

impl App {
    /// Validates the App's own settings, as a create or change sets them.
    /// Its legacy exposure fields were checked when they were set.
    pub fn validated(self) -> Result<Self, String> {
        self.check_settings()?;
        for (key, value) in &self.env {
            validate_env(key, value)?;
            if let Some(refused) = refused_env(key) {
                return Err(refused.refusal(key));
            }
        }
        Ok(self)
    }

    /// Validates an App its Registry record holds, as [`Self::validated`]
    /// does, except that it keeps an `env` key organism refuses, which a
    /// record written before the refusal can hold, and returns a warning for
    /// each. Its Instance never gets a controlled key's value,
    /// and one naming a removed legacy setting
    /// fails to start until a change drops it.
    pub fn restored(self) -> Result<(Self, Vec<String>), String> {
        self.check_settings()?;
        let mut warnings = Vec::new();
        for (key, value) in &self.env {
            validate_env(key, value)?;
            if let Some(refused) = refused_env(key) {
                warnings.push(refused.warning(&self.name, key));
            }
        }
        Ok((self, warnings))
    }

    fn check_settings(&self) -> Result<(), String> {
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
        if self.storage_warn_at_mb == Some(0) {
            return Err("storageWarnAtMb: must be greater than 0".to_string());
        }
        Ok(())
    }

    /// REGISTRY-COMPAT (ADR 0013).
    ///
    /// The labels of the Services an App not yet Committed per Worker has,
    /// `svc:<label>` each: its own, then its legacy Worker Services'.
    pub fn service_labels(&self) -> impl Iterator<Item = &str> {
        std::iter::once(self.name.as_str()).chain(self.worker_services.iter().map(String::as_str))
    }
}

/// The App's script-name rules: 1 to 63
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

/// A variable an Instance's process can carry.
fn validate_env(key: &str, value: &str) -> Result<(), String> {
    if key.is_empty() || key.contains(['=', '\0']) || value.contains('\0') {
        return Err(format!("env: {key:?} is not a valid environment variable"));
    }
    Ok(())
}

/// Why an App may not set an `env` key.
enum Refused {
    /// organism sets or withholds it ([`controlled_env`]).
    Controlled,
}

impl Refused {
    /// A create's or change's 400.
    fn refusal(&self, key: &str) -> String {
        match self {
            Self::Controlled => {
                format!("env: {key} is controlled by organism and can't be set per App")
            }
        }
    }

    /// What a restore logs for a record of App `app` that holds it.
    fn warning(&self, app: &str, key: &str) -> String {
        match self {
            Self::Controlled => format!(
                "App {app} env sets {key} (controlled by organism; its Instance never gets the App's value)"
            ),
        }
    }
}

/// Whether organism controls the environment variable `key`, so an App may
/// not set it: its storage, every `AWS_` setting, which carries the bucket
/// credentials.
pub fn controlled_env(key: &str) -> bool {
    key.starts_with("AWS_")
}

/// Logs the warnings [`App::restored`] or [`Patch::applied`] returns.
pub fn log_warnings(warnings: &[String]) {
    for warning in warnings {
        eprintln!("organismd: warning: {warning}");
    }
}

/// Why an App may not set `key`, if it may not.
fn refused_env(key: &str) -> Option<Refused> {
    controlled_env(key).then_some(Refused::Controlled)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn app(name: &str) -> App {
        App {
            name: name.to_string(),
            memory_mb: None,
            record_requests: true,
            protect: false,
            storage_warn_at_mb: None,
            placement_weight: None,
            env: BTreeMap::new(),
            tailscale: None,
            public: None,
            worker_services: Vec::new(),
            owner: None,
        }
    }

    #[test]
    fn follows_script_name_rules() {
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
        for key in ["AWS_SECRET_ACCESS_KEY", "AWS_PROFILE", "", "A=B"] {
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
                ("FEATURE_FLAG".to_string(), "30".to_string()),
            ]),
            ..app("shop")
        };
        assert!(app.validated().is_ok());
    }

    #[test]
    fn a_restored_app_keeps_refused_env_keys_with_a_warning_each() {
        let stored = App {
            env: BTreeMap::from([
                ("AWS_PROFILE".to_string(), "fleet".to_string()),
                ("AWS_REGION".to_string(), "hi".to_string()),
                ("STAGE".to_string(), "one".to_string()),
            ]),
            ..app("shop")
        };
        let (restored, warnings) = stored.clone().restored().unwrap();
        assert_eq!(restored.env, stored.env);
        assert_eq!(
            warnings,
            [
                "App shop env sets AWS_PROFILE (controlled by organism; its Instance never gets the App's value)",
                "App shop env sets AWS_REGION (controlled by organism; its Instance never gets the App's value)",
            ]
        );
        assert!(stored.validated().is_err());
        // What no Instance's environment can carry is still refused.
        let broken = App {
            env: BTreeMap::from([("A=B".to_string(), "1".to_string())]),
            ..app("shop")
        };
        assert!(broken.restored().is_err());
    }

    #[test]
    fn a_change_refuses_a_refused_env_key_only_when_its_own_env_names_it() {
        let stored = App {
            env: BTreeMap::from([
                ("AWS_PROFILE".to_string(), "fleet".to_string()),
                ("AWS_REGION".to_string(), "hi".to_string()),
            ]),
            ..app("shop")
        };
        // A change without `env` keeps the stored keys, warning as a restore
        // does.
        let patch: Patch = serde_json::from_str(r#"{ "memoryMb": 256 }"#).unwrap();
        let (changed, warnings) = patch.applied(&stored).unwrap();
        assert_eq!(changed.env, stored.env);
        assert_eq!(changed.memory_mb, Some(256));
        assert_eq!(warnings, stored.clone().restored().unwrap().1);
        // One whose `env` names a refused key is refused.
        for env in [
            r#"{ "env": { "AWS_PROFILE": "fleet" } }"#,
            r#"{ "env": { "AWS_REGION": "hi", "STAGE": "two" } }"#,
        ] {
            let patch: Patch = serde_json::from_str(env).unwrap();
            assert!(patch.applied(&stored).is_err(), "{env}");
        }
        // One whose `env` drops them is accepted with no warning.
        let patch: Patch = serde_json::from_str(r#"{ "env": { "STAGE": "two" } }"#).unwrap();
        let (changed, warnings) = patch.applied(&stored).unwrap();
        assert_eq!(
            changed.env,
            BTreeMap::from([("STAGE".to_string(), "two".to_string())])
        );
        assert!(warnings.is_empty());
    }

    #[test]
    fn retired_placement_weight_is_refused_on_new_requests_but_decodes_from_records() {
        for value in ["3", "null"] {
            let input = format!(r#"{{"name":"shop","placementWeight":{value}}}"#);
            let create: NewApp = serde_json::from_str(&input).unwrap();
            assert!(create.into_app().unwrap_err().contains("placementWeight"));
            let patch: Patch =
                serde_json::from_str(&format!(r#"{{"placementWeight":{value}}}"#)).unwrap();
            assert!(patch.refused().unwrap_err().contains("placementWeight"));
        }
        let record: App = serde_json::from_str(r#"{"name":"shop","placementWeight":3}"#).unwrap();
        assert_eq!(record.restored().unwrap().0.placement_weight, Some(3));
    }

    #[test]
    fn a_patch_replaces_only_what_it_names() {
        let base = App {
            memory_mb: Some(256),
            placement_weight: Some(3),
            env: BTreeMap::from([("A".to_string(), "1".to_string())]),
            ..app("shop")
        };
        let patch: Patch = serde_json::from_str(r#"{ "memoryMb": null }"#).unwrap();
        let changed = patch.apply(&base);
        assert_eq!(changed.memory_mb, None);
        assert_eq!(changed.placement_weight, Some(3));
        assert_eq!(changed.env, base.env);
        assert!(serde_json::from_str::<Patch>(r#"{ "name": "other" }"#).is_err());
        assert!(serde_json::from_str::<Patch>(r#"{ "nodes": 2 }"#).is_err());
        assert!(serde_json::from_str::<Patch>(r#"{ "hosts": ["shop.test"] }"#).is_err());
    }

    #[test]
    fn requests_are_recorded_unless_an_app_turns_it_off() {
        // A record from before the setting, and one that never turned it off,
        // are stored as they were: an older organismd refuses the field.
        let record: App = serde_json::from_str(r#"{"name":"shop"}"#).unwrap();
        assert!(record.record_requests);
        assert_eq!(
            serde_json::to_string(&record).unwrap(),
            r#"{"name":"shop"}"#
        );
        let created: NewApp = serde_json::from_str(r#"{"name":"shop"}"#).unwrap();
        assert!(created.into_app().unwrap().record_requests);

        let patch: Patch = serde_json::from_str(r#"{"recordRequests":false}"#).unwrap();
        assert!(patch.changes_settings());
        let off = patch.apply(&record);
        assert_eq!(
            serde_json::to_string(&off).unwrap(),
            r#"{"name":"shop","recordRequests":false}"#
        );
        assert!(!Patch::default().apply(&off).record_requests);
        let settings: CommitSettings = serde_json::from_str(r#"{"recordRequests":true}"#).unwrap();
        assert!(settings.applied(&off).unwrap().0.record_requests);
    }

    #[test]
    fn refuses_app_level_exposure_fields() {
        for (body, field) in [
            (
                r#"{ "name": "shop", "tailscale": { "tags": ["tag:shop"] } }"#,
                "tailscale",
            ),
            (r#"{ "name": "shop", "public": null }"#, "public"),
            (
                r#"{ "name": "shop", "workerServices": [] }"#,
                "workerServices",
            ),
        ] {
            let created: NewApp = serde_json::from_str(body).unwrap();
            let error = created.into_app().unwrap_err();
            assert!(error.starts_with(&format!("{field}: ")), "{body}: {error}");
            let patch = body.replace(r#""name": "shop", "#, "");
            let patch: Patch = serde_json::from_str(&patch).unwrap();
            let error = patch.refused().unwrap_err();
            assert!(error.starts_with(&format!("{field}: ")), "{body}: {error}");
        }
        let created: NewApp =
            serde_json::from_str(r#"{ "name": "shop", "memoryMb": 256 }"#).unwrap();
        assert_eq!(created.into_app().unwrap().memory_mb, Some(256));
        let patch: Patch = serde_json::from_str(r#"{ "memoryMb": 256 }"#).unwrap();
        assert!(patch.refused().is_ok());
    }

    #[test]
    fn a_legacy_record_round_trips_and_a_patch_keeps_its_exposure() {
        let json = r#"{"name":"shop","memoryMb":256,"tailscale":{"tags":["tag:shop"]},"workerServices":["greeter"],"public":{"hostname":"store.example.com"}}"#;
        let app: App = serde_json::from_str(json).unwrap();
        assert_eq!(serde_json::to_string(&app).unwrap(), json);
        assert_eq!(
            app.service_labels().collect::<Vec<_>>(),
            ["shop", "greeter"]
        );
        let changed = serde_json::from_str::<Patch>(r#"{ "memoryMb": null }"#)
            .unwrap()
            .apply(&app);
        assert_eq!(changed.memory_mb, None);
        assert_eq!(changed.tailscale, app.tailscale);
        assert_eq!(changed.public, app.public);
        assert_eq!(changed.worker_services, app.worker_services);
        let json = r#"{"name":"shop"}"#;
        let app: App = serde_json::from_str(json).unwrap();
        assert_eq!(serde_json::to_string(&app).unwrap(), json);
    }
}
