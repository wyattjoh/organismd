//! The daemon's global JSONC config. It holds daemon-level settings only;
//! per-App settings arrive through the API. Bucket credentials never live
//! here: they come from the daemon's environment (see [`Credentials`]).

use std::env;
use std::net::SocketAddr;
use std::path::{Path, PathBuf};

use anyhow::{Context, bail};
use serde::Deserialize;
use sha2::{Digest as _, Sha256};

#[derive(Clone, Debug, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct Config {
    /// The S3 bucket the Organism owns. Each App's Prefix lives inside it.
    pub bucket: String,
    /// An S3-compatible endpoint. Unset means AWS S3.
    #[serde(default)]
    pub endpoint: Option<String>,
    #[serde(default = "default_region")]
    pub region: String,
    /// Where Nodes keep their data directories and asset caches.
    #[serde(default = "default_data_dir")]
    pub data_dir: PathBuf,
    #[serde(default)]
    pub api: ApiConfig,
    #[serde(default)]
    pub lease: LeaseConfig,
    /// The secret broker; unset means organismd brokers no secrets.
    #[serde(default)]
    pub secrets: Option<SecretsConfig>,
    pub celld: CelldConfig,
    pub budget: Budget,
    /// The host's container engine, which every App's containers share.
    #[serde(default)]
    pub containers: ContainersConfig,
    /// organismd's own tailnet node; unset means organismd runs no
    /// `tailscaled` and joins no tailnet.
    #[serde(default)]
    pub tailscale: Option<TailscaleConfig>,
}

#[derive(Clone, Debug, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct ApiConfig {
    /// The Unix socket organismctl talks to.
    #[serde(default = "default_socket")]
    pub socket: PathBuf,
    /// A TCP address that also serves the API, for Alchemy on a laptop or in
    /// CI. Every request on it needs the bearer token from
    /// [`API_TOKEN_ENV`] in the daemon's environment.
    #[serde(default)]
    pub listen: Option<SocketAddr>,
}

impl Default for ApiConfig {
    fn default() -> Self {
        Self {
            socket: default_socket(),
            listen: None,
        }
    }
}

/// The daemon's environment variable holding the TCP API's bearer token.
pub const API_TOKEN_ENV: &str = "ORGANISM_API_TOKEN";

/// The bearer token the TCP API requires, read from the daemon's environment
/// so it never sits in the config file.
pub fn api_token_from_env() -> anyhow::Result<String> {
    match env::var(API_TOKEN_ENV) {
        Ok(token) if !token.trim().is_empty() => Ok(token),
        _ => bail!(
            "api.listen is set, but the API token is missing: set {API_TOKEN_ENV} in organismd's environment"
        ),
    }
}

#[derive(Clone, Debug, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct LeaseConfig {
    /// How long the Bucket lease outlives its last renewal, and so how long a
    /// crashed daemon blocks another from taking over the bucket. organismd
    /// renews it every third of this.
    #[serde(default = "default_lease_ttl_seconds")]
    pub ttl_seconds: u64,
}

impl Default for LeaseConfig {
    fn default() -> Self {
        Self {
            ttl_seconds: default_lease_ttl_seconds(),
        }
    }
}

#[derive(Clone, Debug, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct SecretsConfig {
    /// The loopback address the secrets endpoint serves Nodes' Workers on.
    /// Keep its port fixed: the URL rides in every Deployment. Setting it
    /// needs the age identity from [`crate::secrets::IDENTITY_ENV`] in the
    /// daemon's environment.
    pub listen: SocketAddr,
}

#[derive(Clone, Debug, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct CelldConfig {
    /// The celld release organismd is pinned to; `celld version` must match.
    pub version: String,
    /// How long one `celld deploy` may run. A Commit whose Worker has
    /// containers pulls, saves and uploads their images within it.
    #[serde(default = "default_deploy_timeout_seconds")]
    pub deploy_timeout_seconds: u64,
    /// How long a Roll waits for the App's new Node to serve before it
    /// stops that Node and keeps the old one.
    #[serde(default = "default_roll_timeout_seconds")]
    pub roll_timeout_seconds: u64,
    /// The loopback ports every Node's public port comes from. Keep it out
    /// of the kernel's ephemeral range (`net.ipv4.ip_local_port_range`):
    /// an outgoing connection's source port could otherwise take a Node's
    /// port while it is down, and its Tailscale Service would then proxy to
    /// whatever holds it.
    #[serde(default)]
    pub port_range: PortRange,
}

/// An inclusive range of ports.
#[derive(Clone, Copy, Debug, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct PortRange {
    pub first: u16,
    pub last: u16,
}

impl Default for PortRange {
    /// Below Linux's default ephemeral range, 32768–60999.
    fn default() -> Self {
        Self {
            first: 20000,
            last: 29999,
        }
    }
}

impl PortRange {
    pub fn contains(&self, port: u16) -> bool {
        (self.first..=self.last).contains(&port)
    }

    /// Every port in the range once, starting at `start` (when the range
    /// holds it) and wrapping around past `last` to `first`.
    pub fn starting_at(&self, start: u16) -> impl Iterator<Item = u16> {
        let start = if self.contains(start) {
            start
        } else {
            self.first
        };
        (start..=self.last).chain(self.first..start)
    }
}

impl std::fmt::Display for PortRange {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}-{}", self.first, self.last)
    }
}

/// The container engine settings. They belong to the daemon, never to an
/// App; each unset one falls back to the daemon's own environment variable.
#[derive(Clone, Debug, Default, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct ContainersConfig {
    /// `DOCKER_HOST`: the engine's Unix socket, as a `unix://` URL, for
    /// Nodes and `celld deploy` alike. Unset, celld finds Docker's or
    /// Podman's default socket.
    #[serde(default)]
    pub docker_host: Option<String>,
    /// `DOCKER_CONFIG`: the docker CLI's config directory, with any registry
    /// credentials `celld deploy` pulls with.
    #[serde(default)]
    pub docker_config: Option<PathBuf>,
    /// `CELLD_DOCKER`: the engine CLI `celld deploy` runs, such as `podman`.
    #[serde(default)]
    pub cli: Option<String>,
    /// `CELLD_CONTAINER_PLATFORM`: the platform images are pulled for;
    /// celld defaults to `linux/amd64`.
    #[serde(default)]
    pub platform: Option<String>,
    /// `CELLD_CONTAINER_RUNTIME`: the OCI runtime every container runs
    /// under, such as `runsc` or `kata`, unless its class names one.
    #[serde(default)]
    pub runtime: Option<String>,
    /// `CELLD_CONTAINER_DNS`: the resolvers every container gets.
    #[serde(default)]
    pub dns: Option<Vec<String>>,
}

/// The tailnet node organismd runs. Its OAuth client secret never lives
/// here: it comes from [`crate::tailscale::SECRET_ENV`] in the daemon's
/// environment.
#[derive(Clone, Debug, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct TailscaleConfig {
    /// The node's hostname when it joins. A node that lost its state joins
    /// as a new device, and the tailnet adds a `-N` suffix while the old one
    /// remains.
    #[serde(default = "default_tailscale_hostname")]
    pub hostname: String,
    /// The node's tags, which its auth key carries; the OAuth client must
    /// hold them.
    #[serde(default = "default_tailscale_tags")]
    pub tags: Vec<String>,
    /// The tags of each App's Tailscale Service; a tag the node holds must
    /// own them.
    #[serde(default = "default_tailscale_service_tags")]
    pub service_tags: Vec<String>,
    /// The Tailscale API's base URL. Change it only to test against a fake.
    #[serde(default = "default_tailscale_api_url")]
    pub api_url: String,
    /// The name of the API Service, `svc:<apiService>`, which serves the
    /// Organism API over HTTPS 443 by proxying to `api.listen`; unset means
    /// the API has no Tailscale Service. No App may take this name.
    #[serde(default)]
    pub api_service: Option<String>,
    /// The API Service's tags, required with `apiService` and kept apart
    /// from `serviceTags`, so the tailnet's grants to the API are separate
    /// from its grants to the Apps; a tag the node holds must own them.
    #[serde(default)]
    pub api_service_tags: Option<Vec<String>>,
}

impl TailscaleConfig {
    fn validate(&self) -> anyhow::Result<()> {
        let label = |c: char| c.is_ascii_alphanumeric() || c == '-';
        if self.hostname.is_empty()
            || self.hostname.len() > 63
            || !self.hostname.chars().all(label)
            || self.hostname.starts_with('-')
            || self.hostname.ends_with('-')
        {
            bail!(
                "tailscale.hostname: must be a DNS label of letters, digits and inner hyphens, at most 63 characters"
            );
        }
        if self.tags.is_empty() {
            bail!(
                "tailscale.tags: must name at least one tag; a node hosting services must be tagged"
            );
        }
        if let Some(tag) = self.tags.iter().find(|tag| !valid_tag(tag)) {
            bail!("tailscale.tags: {tag:?} is not a tag; use the form tag:name");
        }
        if self.service_tags.is_empty() {
            bail!("tailscale.serviceTags: must name at least one tag");
        }
        if let Some(tag) = self.service_tags.iter().find(|tag| !valid_tag(tag)) {
            bail!("tailscale.serviceTags: {tag:?} is not a tag; use the form tag:name");
        }
        if !(self.api_url.starts_with("https://") || self.api_url.starts_with("http://")) {
            bail!("tailscale.apiUrl: must be an http:// or https:// URL");
        }
        if let Some(name) = &self.api_service
            && crate::app::validate_name(name).is_err()
        {
            bail!(
                "tailscale.apiService: {name:?} is not a valid service name; use 1 to 63 lowercase letters, digits, or dashes, starting and ending with a letter or digit"
            );
        }
        match (&self.api_service, &self.api_service_tags) {
            (Some(_), None) => bail!(
                "tailscale.apiServiceTags: must be set with apiService, so the tailnet grants access to the API apart from the Apps"
            ),
            (None, Some(_)) => bail!("tailscale.apiServiceTags: is set, but apiService is not"),
            (_, Some(tags)) if tags.is_empty() => {
                bail!("tailscale.apiServiceTags: must name at least one tag")
            }
            (_, Some(tags)) => {
                if let Some(tag) = tags.iter().find(|tag| !valid_tag(tag)) {
                    bail!("tailscale.apiServiceTags: {tag:?} is not a tag; use the form tag:name");
                }
            }
            (None, None) => {}
        }
        Ok(())
    }
}

/// Whether `tag` has Tailscale's `tag:name` form: a letter, then letters,
/// digits and hyphens.
pub fn valid_tag(tag: &str) -> bool {
    tag.strip_prefix("tag:").is_some_and(|name| {
        name.starts_with(|c: char| c.is_ascii_alphabetic())
            && name.chars().all(|c| c.is_ascii_alphanumeric() || c == '-')
    })
}

/// The share of the host every Node together may use.
#[derive(Clone, Debug, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct Budget {
    pub memory_mb: u64,
    pub placement_weight: u64,
}

impl Config {
    pub fn load(path: &Path) -> anyhow::Result<Self> {
        let text = std::fs::read_to_string(path)
            .with_context(|| format!("read config {}", path.display()))?;
        Self::parse(&text).with_context(|| format!("invalid config {}", path.display()))
    }

    pub fn parse(text: &str) -> anyhow::Result<Self> {
        let value: serde_json::Value =
            jsonc_parser::parse_to_serde_value(text, &Default::default())
                .map_err(|error| anyhow::anyhow!("{error}"))?;
        let config: Self = serde_path_to_error::deserialize(value).map_err(|error| {
            let path = error.path().to_string();
            if path == "." {
                anyhow::anyhow!("{}", error.inner())
            } else {
                anyhow::anyhow!("{path}: {}", error.inner())
            }
        })?;
        config.validate()?;
        Ok(config)
    }

    /// The Organism's id: 32 hex digits derived from the bucket it owns, so
    /// every daemon that ever holds the bucket reports the same one.
    pub fn organism_id(&self) -> String {
        let bucket = format!(
            "{}\n{}\n{}",
            self.endpoint.as_deref().unwrap_or(""),
            self.region,
            self.bucket
        );
        Sha256::digest(bucket.as_bytes())[..16]
            .iter()
            .map(|byte| format!("{byte:02x}"))
            .collect()
    }

    fn validate(&self) -> anyhow::Result<()> {
        if self.bucket.is_empty() || self.bucket.contains('/') {
            bail!("bucket: must be a bucket name without a prefix");
        }
        let http =
            |endpoint: &String| endpoint.starts_with("http://") || endpoint.starts_with("https://");
        if !self.endpoint.as_ref().is_none_or(http) {
            bail!("endpoint: must be an http:// or https:// URL");
        }
        if self.region.is_empty() {
            bail!("region: must not be empty");
        }
        if let Some(secrets) = &self.secrets
            && !secrets.listen.ip().is_loopback()
        {
            bail!("secrets.listen: must be a loopback address, which only this host's Nodes reach");
        }
        if self.lease.ttl_seconds < 3 {
            bail!("lease.ttlSeconds: must be at least 3");
        }
        if self.celld.version.is_empty() {
            bail!("celld.version: must not be empty");
        }
        if self.celld.deploy_timeout_seconds == 0 {
            bail!("celld.deployTimeoutSeconds: must be greater than 0");
        }
        if self.celld.roll_timeout_seconds == 0 {
            bail!("celld.rollTimeoutSeconds: must be greater than 0");
        }
        let ports = self.celld.port_range;
        if ports.first == 0 || ports.first > ports.last {
            bail!(
                "celld.portRange: must name ports first through last, with 0 < first <= last; got {ports}"
            );
        }
        let listeners = [
            ("api.listen", self.api.listen),
            ("secrets.listen", self.secrets.as_ref().map(|s| s.listen)),
        ];
        for (field, listen) in listeners {
            if let Some(listen) = listen
                && ports.contains(listen.port())
            {
                bail!(
                    "celld.portRange: {ports} overlaps {field} ({listen}); Node ports must not collide with organismd's own listeners"
                );
            }
        }
        self.containers.validate()?;
        if let Some(tailscale) = &self.tailscale {
            tailscale.validate()?;
            if tailscale.api_service.is_some() && self.api.listen.is_none() {
                bail!(
                    "tailscale.apiService: the API Service proxies to api.listen, which is not set"
                );
            }
        }
        if self.budget.memory_mb == 0 {
            bail!("budget.memoryMb: must be greater than 0");
        }
        if self.budget.placement_weight == 0 {
            bail!("budget.placementWeight: must be greater than 0");
        }
        Ok(())
    }
}

impl ContainersConfig {
    fn validate(&self) -> anyhow::Result<()> {
        if let Some(host) = &self.docker_host
            && host.strip_prefix("unix://").is_none_or(str::is_empty)
        {
            bail!(
                "containers.dockerHost: must be a unix:// URL; celld reaches the engine only over a Unix socket"
            );
        }
        let blank =
            |value: &Option<String>| value.as_ref().is_some_and(|value| value.trim().is_empty());
        for (field, value) in [
            ("cli", &self.cli),
            ("platform", &self.platform),
            ("runtime", &self.runtime),
        ] {
            if blank(value) {
                bail!("containers.{field}: must not be empty");
            }
        }
        if let Some(dns) = &self.dns
            && dns
                .iter()
                .any(|resolver| resolver.parse::<std::net::IpAddr>().is_err())
        {
            bail!("containers.dns: must list IP addresses");
        }
        Ok(())
    }
}

/// Bucket credentials read from the daemon's environment and handed to every
/// Node, so no secret sits in the config file.
#[derive(Clone)]
pub struct Credentials {
    pub access_key_id: String,
    pub secret_access_key: String,
    pub session_token: Option<String>,
}

impl Credentials {
    pub fn from_env() -> anyhow::Result<Self> {
        let read = |key: &str| env::var(key).ok().filter(|value| !value.is_empty());
        let (Some(access_key_id), Some(secret_access_key)) =
            (read("AWS_ACCESS_KEY_ID"), read("AWS_SECRET_ACCESS_KEY"))
        else {
            bail!(
                "bucket credentials are missing: set AWS_ACCESS_KEY_ID and AWS_SECRET_ACCESS_KEY in organismd's environment"
            );
        };
        Ok(Self {
            access_key_id,
            secret_access_key,
            session_token: read("AWS_SESSION_TOKEN"),
        })
    }

    /// The environment celld reads them from.
    pub fn env(&self) -> Vec<(&'static str, &str)> {
        let mut env = vec![
            ("AWS_ACCESS_KEY_ID", self.access_key_id.as_str()),
            ("AWS_SECRET_ACCESS_KEY", self.secret_access_key.as_str()),
        ];
        if let Some(token) = &self.session_token {
            env.push(("AWS_SESSION_TOKEN", token));
        }
        env
    }
}

fn default_deploy_timeout_seconds() -> u64 {
    600
}

fn default_roll_timeout_seconds() -> u64 {
    120
}

fn default_lease_ttl_seconds() -> u64 {
    30
}

fn default_tailscale_hostname() -> String {
    "organism".to_string()
}

fn default_tailscale_tags() -> Vec<String> {
    vec!["tag:organism".to_string()]
}

fn default_tailscale_service_tags() -> Vec<String> {
    vec!["tag:organism-svc".to_string()]
}

fn default_tailscale_api_url() -> String {
    "https://api.tailscale.com".to_string()
}

fn default_region() -> String {
    "us-east-1".to_string()
}

fn xdg_dir(var: &str, fallback: &str) -> PathBuf {
    env::var_os(var)
        .filter(|value| !value.is_empty())
        .map(PathBuf::from)
        .unwrap_or_else(|| {
            PathBuf::from(env::var_os("HOME").unwrap_or_else(|| "/".into())).join(fallback)
        })
}

fn default_data_dir() -> PathBuf {
    xdg_dir("XDG_STATE_HOME", ".local/state").join("organism")
}

pub fn default_config_path() -> PathBuf {
    xdg_dir("XDG_CONFIG_HOME", ".config").join("organism/config.jsonc")
}

/// The API socket's default: under the user's runtime directory, or else
/// under their state directory. Never under a shared directory such as
/// `/tmp`, where another user could claim the path first.
pub fn default_socket() -> PathBuf {
    match env::var_os("XDG_RUNTIME_DIR").filter(|value| !value.is_empty()) {
        Some(runtime) => PathBuf::from(runtime).join("organism/organismd.sock"),
        None => default_data_dir().join("run/organismd.sock"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const VALID: &str = r#"{
        // comments are allowed
        "bucket": "organism",
        "endpoint": "http://127.0.0.1:9000",
        "celld": { "version": "0.6.0" },
        "budget": { "memoryMb": 4096, "placementWeight": 8 },
    }"#;

    #[test]
    fn parses_jsonc_with_defaults() {
        let config = Config::parse(VALID).unwrap();
        assert_eq!(config.bucket, "organism");
        assert_eq!(config.region, "us-east-1");
        assert_eq!(config.celld.version, "0.6.0");
        assert_eq!(config.celld.deploy_timeout_seconds, 600);
        assert_eq!(config.celld.roll_timeout_seconds, 120);
        assert!(config.containers.docker_host.is_none());
    }

    #[test]
    fn checks_the_container_engine_settings() {
        let with = |containers: &str| {
            VALID.replace(
                "\"budget\"",
                &format!("\"containers\": {containers}, \"budget\""),
            )
        };
        let config = Config::parse(&with(
            r#"{ "dockerHost": "unix:///run/docker.sock", "runtime": "runsc", "dns": ["1.1.1.1"] }"#,
        ))
        .unwrap();
        assert_eq!(config.containers.runtime.as_deref(), Some("runsc"));
        for (containers, field) in [
            (r#"{ "dockerHost": "tcp://127.0.0.1:2375" }"#, "dockerHost"),
            (r#"{ "runtime": "" }"#, "runtime"),
            (r#"{ "dns": ["resolver.example"] }"#, "dns"),
        ] {
            let error = Config::parse(&with(containers)).unwrap_err();
            assert!(
                error
                    .to_string()
                    .starts_with(&format!("containers.{field}: ")),
                "{error}"
            );
        }
    }

    #[test]
    fn names_the_offending_field() {
        let error = Config::parse(&VALID.replace("\"memoryMb\"", "\"memory\"")).unwrap_err();
        assert!(
            error.to_string().contains("unknown field `memory`"),
            "{error}"
        );

        let error = Config::parse(&VALID.replace("4096", "\"nope\"")).unwrap_err();
        assert!(
            error.to_string().starts_with("budget.memoryMb: "),
            "{error}"
        );

        let error = Config::parse(&VALID.replace(
            "\"budget\"",
            r#""ingress": { "listen": "127.0.0.1:8080" }, "budget""#,
        ))
        .unwrap_err();
        assert!(
            error.to_string().contains("unknown field `ingress`"),
            "{error}"
        );
    }

    #[test]
    fn checks_the_roll_timeout() {
        let with = |seconds: u64| {
            VALID.replace(
                r#""version": "0.6.0""#,
                &format!(r#""version": "0.6.0", "rollTimeoutSeconds": {seconds}"#),
            )
        };
        assert_eq!(
            Config::parse(&with(5)).unwrap().celld.roll_timeout_seconds,
            5
        );
        let error = Config::parse(&with(0)).unwrap_err();
        assert!(
            error.to_string().starts_with("celld.rollTimeoutSeconds: "),
            "{error}"
        );
    }

    #[test]
    fn rejects_a_bucket_with_a_prefix() {
        let error = Config::parse(&VALID.replace("\"organism\"", "\"organism/x\"")).unwrap_err();
        assert!(error.to_string().starts_with("bucket: "), "{error}");
    }

    #[test]
    fn checks_the_tailscale_settings() {
        let with = |tailscale: &str| {
            VALID.replace(
                "\"budget\"",
                &format!("\"tailscale\": {tailscale}, \"budget\""),
            )
        };
        assert!(Config::parse(VALID).unwrap().tailscale.is_none());
        let config = Config::parse(&with("{}")).unwrap();
        let tailscale = config.tailscale.unwrap();
        assert_eq!(tailscale.hostname, "organism");
        assert_eq!(tailscale.tags, ["tag:organism"]);
        assert_eq!(tailscale.service_tags, ["tag:organism-svc"]);
        assert_eq!(tailscale.api_url, "https://api.tailscale.com");
        assert_eq!(tailscale.api_service, None);
        assert_eq!(tailscale.api_service_tags, None);
        for (tailscale, field) in [
            (r#"{ "hostname": "my_host" }"#, "hostname"),
            (r#"{ "hostname": "-host" }"#, "hostname"),
            (r#"{ "tags": [] }"#, "tags"),
            (r#"{ "tags": ["organism"] }"#, "tags"),
            (r#"{ "tags": ["tag:9lives"] }"#, "tags"),
            (r#"{ "serviceTags": [] }"#, "serviceTags"),
            (r#"{ "serviceTags": ["svc"] }"#, "serviceTags"),
            (r#"{ "apiUrl": "api.tailscale.com" }"#, "apiUrl"),
            (
                r#"{ "apiService": "Organism_API", "apiServiceTags": ["tag:api"] }"#,
                "apiService",
            ),
            (r#"{ "apiService": "organism-api" }"#, "apiServiceTags"),
            (r#"{ "apiServiceTags": ["tag:api"] }"#, "apiServiceTags"),
            (
                r#"{ "apiService": "organism-api", "apiServiceTags": [] }"#,
                "apiServiceTags",
            ),
            (
                r#"{ "apiService": "organism-api", "apiServiceTags": ["api"] }"#,
                "apiServiceTags",
            ),
            // api.listen isn't set.
            (
                r#"{ "apiService": "organism-api", "apiServiceTags": ["tag:api"] }"#,
                "apiService",
            ),
        ] {
            let error = Config::parse(&with(tailscale)).unwrap_err();
            assert!(
                error
                    .to_string()
                    .starts_with(&format!("tailscale.{field}: ")),
                "{error}"
            );
        }
        let listening = with(r#"{ "apiService": "organism-api", "apiServiceTags": ["tag:api"] }"#)
            .replace(
                "\"budget\"",
                "\"api\": { \"listen\": \"127.0.0.1:7000\" }, \"budget\"",
            );
        let tailscale = Config::parse(&listening).unwrap().tailscale.unwrap();
        assert_eq!(tailscale.api_service.as_deref(), Some("organism-api"));
        assert_eq!(tailscale.api_service_tags.unwrap(), ["tag:api"]);
    }

    #[test]
    fn serves_secrets_on_loopback_only() {
        let with = |listen: &str| {
            VALID.replace(
                "\"budget\"",
                &format!("\"secrets\": {{ \"listen\": \"{listen}\" }}, \"budget\""),
            )
        };
        let config = Config::parse(&with("127.0.0.1:7443")).unwrap();
        assert_eq!(config.secrets.unwrap().listen.port(), 7443);
        let error = Config::parse(&with("0.0.0.0:7443")).unwrap_err();
        assert!(error.to_string().starts_with("secrets.listen: "), "{error}");
    }

    #[test]
    fn checks_the_node_port_range() {
        let config = Config::parse(VALID).unwrap();
        assert_eq!(config.celld.port_range, PortRange::default());
        let with = |range: &str, extra: &str| {
            VALID
                .replace(
                    r#""version": "0.6.0""#,
                    &format!(r#""version": "0.6.0", "portRange": {range}"#),
                )
                .replace("\"budget\"", &format!("{extra}\"budget\""))
        };
        let config = Config::parse(&with(r#"{ "first": 40000, "last": 40000 }"#, "")).unwrap();
        assert_eq!(
            config.celld.port_range,
            PortRange {
                first: 40000,
                last: 40000
            }
        );
        for (range, extra, message) in [
            (r#"{ "first": 0, "last": 10 }"#, "", "0 < first <= last"),
            (r#"{ "first": 30, "last": 20 }"#, "", "0 < first <= last"),
            (
                r#"{ "first": 7000, "last": 7999 }"#,
                r#""api": { "listen": "127.0.0.1:7000" }, "#,
                "overlaps api.listen",
            ),
            (
                r#"{ "first": 7000, "last": 7999 }"#,
                r#""secrets": { "listen": "127.0.0.1:7999" }, "#,
                "overlaps secrets.listen",
            ),
        ] {
            let error = Config::parse(&with(range, extra)).unwrap_err().to_string();
            assert!(
                error.starts_with("celld.portRange: ") && error.contains(message),
                "{error}"
            );
        }
        // Next to, not in, the range.
        Config::parse(&with(
            r#"{ "first": 7001, "last": 7999 }"#,
            r#""api": { "listen": "127.0.0.1:7000" }, "#,
        ))
        .unwrap();
    }

    #[test]
    fn walks_a_port_range_from_any_port() {
        let range = PortRange {
            first: 10,
            last: 13,
        };
        let walk = |start| range.starting_at(start).collect::<Vec<_>>();
        assert_eq!(walk(12), [12, 13, 10, 11]);
        assert_eq!(walk(10), [10, 11, 12, 13]);
        assert_eq!(walk(13), [13, 10, 11, 12]);
        assert_eq!(walk(99), [10, 11, 12, 13]);
    }
}
