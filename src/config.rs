//! The daemon's global JSONC config. It holds daemon-level settings only;
//! per-App settings arrive through the API. Bucket credentials never live
//! here: they come from the daemon's environment (see [`Credentials`]).

use std::env;
use std::net::SocketAddr;
use std::path::{Path, PathBuf};

use anyhow::{Context, bail};
use serde::{Deserialize, Serialize};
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
    /// Configures the age identity for sealed Commit bindings, State and storage.
    #[serde(default)]
    pub secrets: Option<SecretsConfig>,
    pub celld: CelldConfig,
    /// Seconds allowed for a replacement Instance to become ready.
    #[serde(default = "default_roll_timeout_seconds")]
    pub roll_timeout_seconds: u64,
    #[serde(default)]
    pub limits: LimitsConfig,
    #[serde(default)]
    pub d1: D1Config,
    #[serde(default)]
    pub operator: OperatorConfig,
    pub budget: Budget,
    /// The host's container engine, which every App's containers share.
    #[serde(default)]
    pub containers: ContainersConfig,
    /// organismd's own tailnet node; unset means organismd runs no
    /// `tailscaled` and joins no tailnet.
    #[serde(default)]
    pub tailscale: Option<TailscaleConfig>,
    /// Apps' public hostnames, served through Cloudflare Tunnel and Pingap;
    /// unset means no App may ask for one.
    #[serde(default)]
    pub public: Option<PublicConfig>,
    /// How every Node is confined.
    #[serde(default)]
    pub sandbox: SandboxConfig,
    /// Which bucket credentials each App's Nodes hold; unset means every
    /// Node holds organismd's own, as `shared` does, with a warning.
    #[serde(default)]
    pub storage_credentials: Option<StorageCredentialsConfig>,
}

/// Workerd Instance memory and router request limits.
#[derive(Clone, Debug, Deserialize, PartialEq, Eq, Serialize)]
#[serde(default, rename_all = "camelCase", deny_unknown_fields)]
pub struct LimitsConfig {
    pub mode: LimitsMode,
    pub max_request_body_bytes: u64,
}

impl Default for LimitsConfig {
    fn default() -> Self {
        Self {
            mode: LimitsMode::default(),
            max_request_body_bytes: MAX_REQUEST_BODY_BYTES,
        }
    }
}

/// Which bucket credentials each App's Nodes, `celld deploy` and operator
/// commands hold. organismd itself always keeps its own. Its `Default`,
/// `shared`, is what an unset section means.
#[derive(Clone, Debug, Default, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct StorageCredentialsConfig {
    pub mode: StorageMode,
    /// The store whose admin API issues per-App credentials; required by
    /// `prefix`, refused by `shared`.
    #[serde(default)]
    pub backend: Option<StorageBackend>,
    /// The admin identity organismd issues credentials with; unset means
    /// its own bucket credentials. Its secret is read from
    /// `admin_secret_key_file`, so it never sits in the config file.
    #[serde(default)]
    pub admin_access_key_id: Option<String>,
    /// A file holding the admin identity's secret key, owned by organismd's
    /// uid and readable by no one else.
    #[serde(default)]
    pub admin_secret_key_file: Option<PathBuf>,
    /// The Cloudflare account whose API the `r2` backend creates each
    /// App's bucket and token through.
    #[serde(default)]
    pub account_id: Option<String>,
    /// A file holding the Cloudflare API token the `r2` backend calls with,
    /// owned by organismd's uid and readable by no one else.
    #[serde(default)]
    pub api_token_file: Option<PathBuf>,
}

#[derive(Clone, Copy, Debug, Default, Deserialize, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub enum StorageMode {
    /// Every App holds organismd's own credentials, which reach every
    /// Prefix and organismd's state.
    #[default]
    Shared,
    /// Each App holds credentials that reach only its own Prefix.
    Prefix,
    /// Each App gets a bucket of its own and credentials that reach only
    /// it, for stores that can't confine a key to a Prefix.
    BucketPerApp,
}

#[derive(Clone, Copy, Debug, Deserialize, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub enum StorageBackend {
    /// MinIO's admin API: a user and a canned policy per App.
    Minio,
    /// AWS IAM: a user with an inline policy and an access key per App.
    Aws,
    /// SeaweedFS's embedded IAM API: a user with an inline policy per App.
    Seaweedfs,
    /// Cloudflare's API: an R2 bucket and a token scoped to it per App.
    R2,
}

impl StorageCredentialsConfig {
    fn validate(&self, endpoint: Option<&str>) -> anyhow::Result<()> {
        match (self.mode, self.backend) {
            (StorageMode::BucketPerApp, Some(StorageBackend::R2)) => {}
            (StorageMode::BucketPerApp, _) => bail!(
                "storageCredentials.backend: bucketPerApp needs the backend that creates each App's bucket, \"r2\""
            ),
            (StorageMode::Prefix, Some(StorageBackend::R2)) => bail!(
                "storageCredentials.backend: r2 can't confine a key to a Prefix; use mode bucketPerApp"
            ),
            (StorageMode::Prefix, None) => bail!(
                "storageCredentials.backend: prefix mode needs the backend that issues each App's credentials, such as \"minio\""
            ),
            (StorageMode::Shared, Some(_)) => bail!(
                "storageCredentials.backend: shared mode issues no credentials, so it takes no backend"
            ),
            (StorageMode::Prefix, Some(StorageBackend::Minio)) if endpoint.is_none() => bail!(
                "storageCredentials.backend: minio needs endpoint, the MinIO server whose admin API issues credentials"
            ),
            (StorageMode::Prefix, Some(StorageBackend::Seaweedfs)) if endpoint.is_none() => bail!(
                "storageCredentials.backend: seaweedfs needs endpoint, the SeaweedFS S3 gateway whose embedded IAM API issues credentials"
            ),
            _ => {}
        }
        let r2 = self.backend == Some(StorageBackend::R2);
        match (&self.account_id, &self.api_token_file) {
            (None, _) if r2 => bail!(
                "storageCredentials.accountId: r2 needs the Cloudflare account its buckets and tokens belong to"
            ),
            (_, None) if r2 => bail!(
                "storageCredentials.apiTokenFile: r2 needs a file holding the Cloudflare API token that creates each App's bucket and token"
            ),
            (Some(id), _) if id.trim().is_empty() => {
                bail!("storageCredentials.accountId: must not be empty")
            }
            (Some(_), _) if !r2 => {
                bail!("storageCredentials.accountId: only the r2 backend takes it")
            }
            (_, Some(_)) if !r2 => {
                bail!("storageCredentials.apiTokenFile: only the r2 backend takes it")
            }
            _ => {}
        }
        if r2 && self.admin_access_key_id.is_some() {
            bail!(
                "storageCredentials.adminAccessKeyId: r2 issues with apiTokenFile, not an S3 admin key"
            );
        }
        match (&self.admin_access_key_id, &self.admin_secret_key_file) {
            (Some(_), None) => {
                bail!("storageCredentials.adminSecretKeyFile: must be set with adminAccessKeyId")
            }
            (None, Some(_)) => {
                bail!("storageCredentials.adminAccessKeyId: must be set with adminSecretKeyFile")
            }
            (Some(id), Some(_)) if id.trim().is_empty() => {
                bail!("storageCredentials.adminAccessKeyId: must not be empty")
            }
            _ => Ok(()),
        }
    }
}

/// How every Node is confined (ADR 0011).
#[derive(Clone, Debug, Default, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct SandboxConfig {
    #[serde(default)]
    pub mode: SandboxMode,
    /// More paths every Node may read, for a host whose celld needs one the
    /// sandbox doesn't grant.
    #[serde(default)]
    pub read_paths: Vec<PathBuf>,
    /// The Apps whose Nodes may connect to the TCP API, such as the
    /// console; every other Node is denied its port.
    #[serde(default)]
    pub api_apps: Vec<String>,
}

/// Whether Instance memory is limited by cgroup v2.
#[derive(Clone, Copy, Debug, Default, Deserialize, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum LimitsMode {
    /// Refuse startup unless a delegated cgroup v2 memory subtree is available.
    #[default]
    Cgroup,
    /// Run Instances without an OS memory limit.
    None,
}

#[derive(Clone, Copy, Debug, Default, Deserialize, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub enum SandboxMode {
    /// Every Node runs in its own Landlock domain; organismd refuses to
    /// start without Landlock ABI 9.
    #[default]
    Landlock,
    /// Nodes run unconfined, with organismd's uid and all it can reach.
    None,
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

/// The daemon's environment variable holding the TCP API's break-glass
/// admin token.
pub const API_TOKEN_ENV: &str = "ORGANISM_API_TOKEN";

/// The optional break-glass admin token of the TCP API, read from the
/// daemon's environment so it never sits in the config file (ADR 0016);
/// unset or blank, only stored API tokens authenticate.
pub fn api_token_from_env() -> Option<String> {
    env::var(API_TOKEN_ENV)
        .ok()
        .filter(|token| !token.trim().is_empty())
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
    /// The file holding the age identity (`AGE-SECRET-KEY-1…`) that seals App
    /// secrets and State; unset reads the systemd credential from
    /// `$CREDENTIALS_DIRECTORY` instead.
    #[serde(default)]
    pub identity_file: Option<PathBuf>,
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
    /// The loopback ports every Node's ports come from, a block of
    /// `BLOCK_PORTS` for each App. Keep it out
    /// of the kernel's ephemeral range (`net.ipv4.ip_local_port_range`):
    /// an outgoing connection's source port could otherwise take a Node's
    /// port while it is down, and its Tailscale Service would then proxy to
    /// whatever holds it.
    #[serde(default)]
    pub port_range: PortRange,
    /// celld's epoch GC grace (`CELLD_LTX_RETENTION_SECS`) for every Node
    /// whose App's `env` doesn't set its own: how old a superseded epoch's
    /// newest object must be before the cell's owner deletes it. Unset
    /// leaves epoch GC off, celld's default.
    #[serde(default)]
    pub ltx_retention_seconds: Option<u64>,
    /// celld's idle eviction (`CELLD_IDLE_EVICT_S`), in seconds, for every
    /// Node whose App's `env` doesn't set its own. Unset keeps an idle cell
    /// resident until memory pressure or the residency cap removes it,
    /// celld's default.
    #[serde(default)]
    pub idle_evict_seconds: Option<u64>,
    /// celld's resident-cell cap (`CELLD_MAX_RESIDENT_CELLS`) for every Node
    /// whose App's `env` doesn't set its own. Unset leaves residency
    /// uncapped, celld's default.
    #[serde(default)]
    pub max_resident_cells: Option<u64>,
    /// celld's request body limit (`CELLD_MAX_REQUEST_BODY_BYTES`), in bytes,
    /// for every Node whose App's `env` doesn't set its own; at most
    /// [`MAX_REQUEST_BODY_BYTES`]. Unset keeps celld's 1 GiB.
    #[serde(default)]
    pub max_request_body_bytes: Option<u64>,
}

/// celld 0.6.3's default and ceiling for `CELLD_MAX_REQUEST_BODY_BYTES`
/// (`DEFAULT_MAX_REQUEST_BODY_BYTES`, 1 GiB): a Node given more refuses to
/// start. Recheck it on a celld bump.
pub const MAX_REQUEST_BODY_BYTES: u64 = 1 << 30;

impl CelldConfig {
    /// The celld variables the daemon config's idle eviction, resident-cell
    /// cap and request body limit set on every Node whose App's `env`
    /// doesn't: one per key that is set.
    pub fn node_limits(&self) -> Vec<(&'static str, String)> {
        [
            (crate::celld::IDLE_EVICT_ENV, self.idle_evict_seconds),
            (
                crate::celld::MAX_RESIDENT_CELLS_ENV,
                self.max_resident_cells,
            ),
            (
                crate::celld::MAX_REQUEST_BODY_ENV,
                self.max_request_body_bytes,
            ),
        ]
        .into_iter()
        .filter_map(|(key, value)| Some((key, value?.to_string())))
        .collect()
    }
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

/// How many ports an App's block holds: a public and an operator port for
/// each of the two Nodes a Roll runs side by side.
pub const BLOCK_PORTS: u16 = 4;

impl PortRange {
    pub fn contains(&self, port: u16) -> bool {
        (self.first..=self.last).contains(&port)
    }

    /// How many whole blocks the range holds. Blocks start at `first` and
    /// every `BLOCK_PORTS` ports after it; ports past the last whole one go
    /// unused.
    fn block_count(&self) -> u32 {
        (u32::from(self.last) + 1).saturating_sub(u32::from(self.first)) / u32::from(BLOCK_PORTS)
    }

    /// The first port of the block at `index`.
    fn block_at(&self, index: u32) -> u16 {
        (u32::from(self.first) + index * u32::from(BLOCK_PORTS)) as u16
    }

    /// The block holding `port`, when the range has a whole one there.
    pub fn block_of(&self, port: u16) -> Option<u16> {
        let index = u32::from(port.checked_sub(self.first)? / BLOCK_PORTS);
        (index < self.block_count()).then(|| self.block_at(index))
    }

    /// Every block in the range once, starting at the one holding `start`
    /// (when the range has it) and wrapping around past the last to the
    /// first.
    pub fn blocks_from(&self, start: u16) -> impl Iterator<Item = u16> + use<> {
        let range = *self;
        let count = range.block_count();
        let at = range.block_of(start).map_or(0, |block| {
            u32::from(block - range.first) / u32::from(BLOCK_PORTS)
        });
        (0..count).map(move |step| range.block_at((at + step) % count))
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
    /// tailscaled's UDP port for peer traffic; 0, the default, picks a
    /// random one. Fix it and open it in the host's firewall so peers reach
    /// the node directly instead of through DERP.
    #[serde(default)]
    pub port: u16,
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
        check_tags("tailscale.tags", &self.tags).map_err(anyhow::Error::msg)?;
        check_tags("tailscale.serviceTags", &self.service_tags).map_err(anyhow::Error::msg)?;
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
            (_, Some(tags)) => {
                check_tags("tailscale.apiServiceTags", tags).map_err(anyhow::Error::msg)?
            }
            (None, None) => {}
        }
        Ok(())
    }
}

/// Checks that the setting `field` names at least one tag, each in
/// Tailscale's `tag:name` form.
pub fn check_tags(field: &str, tags: &[String]) -> Result<(), String> {
    if tags.is_empty() {
        return Err(format!("{field}: must name at least one tag"));
    }
    if let Some(tag) = tags.iter().find(|tag| !valid_tag(tag)) {
        return Err(format!(
            "{field}: {tag:?} is not a tag; use the form tag:name"
        ));
    }
    Ok(())
}

/// Whether `tag` has Tailscale's `tag:name` form: a letter, then letters,
/// digits and hyphens.
pub fn valid_tag(tag: &str) -> bool {
    tag.strip_prefix("tag:").is_some_and(|name| {
        name.starts_with(|c: char| c.is_ascii_alphabetic())
            && name.chars().all(|c| c.is_ascii_alphanumeric() || c == '-')
    })
}

/// Public hostnames for Apps: Cloudflare Tunnel carries each request to
/// Pingap on `pingap.listen`, which routes it by `Host` to its App's Node.
#[derive(Clone, Debug, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct PublicConfig {
    /// The DNS domains an App's public hostname is one label under. The
    /// first gives each App that names no hostname `<app>.<domain>`.
    pub domains: Vec<String>,
    /// The file holding the Cloudflare Tunnel's token, so the token never
    /// sits in the config file.
    pub tunnel_token_file: PathBuf,
    pub pingap: PingapConfig,
}

#[derive(Clone, Debug, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct PingapConfig {
    /// The loopback address Pingap listens on, which the tunnel proxies to.
    pub listen: SocketAddr,
}

impl PublicConfig {
    /// Validates the section and normalizes its domains: lowercased,
    /// without a trailing dot, each once.
    fn validate(&mut self) -> anyhow::Result<()> {
        if self.domains.is_empty() {
            bail!("public.domains: must name at least one domain");
        }
        let mut domains = Vec::with_capacity(self.domains.len());
        for domain in &self.domains {
            let Some(normal) = dns_name(domain).filter(|name| name.contains('.')) else {
                bail!(
                    "public.domains: {domain:?} is not a domain; use a DNS name of at least two labels, such as example.com"
                );
            };
            if !domains.contains(&normal) {
                domains.push(normal);
            }
        }
        self.domains = domains;
        if self.tunnel_token_file.as_os_str().is_empty() {
            bail!("public.tunnelTokenFile: must not be empty");
        }
        let listen = self.pingap.listen;
        if !listen.ip().is_loopback() || listen.port() == 0 {
            bail!(
                "public.pingap.listen: must be a loopback address with a fixed port, which only the tunnel on this host reaches; got {listen}"
            );
        }
        Ok(())
    }

    /// REGISTRY-COMPAT (ADR 0013).
    ///
    /// The public hostname `app` asks for: its own, else `<app>.<first
    /// domain>`. `None` when the App has no public endpoint.
    pub fn hostname(&self, app: &crate::app::App) -> Option<String> {
        let public = app.public.as_ref()?;
        Some(match &public.hostname {
            Some(hostname) => hostname.clone(),
            None => self.default_hostname(&app.name),
        })
    }

    /// REGISTRY-COMPAT (ADR 0013).
    ///
    /// The hostname of the App `name` when it names none: `<name>.<first
    /// domain>`.
    pub fn default_hostname(&self, name: &str) -> String {
        format!("{name}.{}", self.domains[0])
    }

    /// Checks that `hostname`, a normalized DNS name, is exactly one label
    /// under one of the domains, which their wildcard DNS records and
    /// certificates cover.
    pub fn check_hostname(&self, hostname: &str) -> Result<(), String> {
        let under = |domain: &String| {
            hostname
                .split_once('.')
                .is_some_and(|(_, parent)| parent == domain)
        };
        if hostname.len() <= MAX_DNS_NAME && self.domains.iter().any(under) {
            return Ok(());
        }
        Err(format!(
            "public.hostname: {hostname} is not one label under a public domain of this Organism ({})",
            self.domains.join(", ")
        ))
    }
}

/// The longest DNS name, without its trailing dot.
const MAX_DNS_NAME: usize = 253;

/// `name` as a normalized DNS name (lowercased, without a trailing dot),
/// when it is one: dot-separated labels of 1 to 63 letters, digits and
/// inner hyphens, at most 253 characters in all.
pub fn dns_name(name: &str) -> Option<String> {
    let name = name.strip_suffix('.').unwrap_or(name).to_ascii_lowercase();
    let label = |label: &str| {
        !label.is_empty()
            && label.len() <= 63
            && !label.starts_with('-')
            && !label.ends_with('-')
            && label
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || byte == b'-')
    };
    (name.len() <= MAX_DNS_NAME && name.split('.').all(label)).then_some(name)
}

/// The share of the host every Node together may use.
#[derive(Clone, Debug, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct Budget {
    pub memory_mb: u64,
    pub placement_weight: u64,
}

impl Config {
    /// The port of `endpoint` when it is on this host's loopback, such as a
    /// local MinIO, which no Node's port may take.
    pub fn loopback_endpoint_port(&self) -> Option<u16> {
        let url = reqwest::Url::parse(self.endpoint.as_deref()?).ok()?;
        let host = url
            .host_str()?
            .trim_start_matches('[')
            .trim_end_matches(']');
        let loopback = host == "localhost"
            || host
                .parse::<std::net::IpAddr>()
                .is_ok_and(|address| address.is_loopback());
        loopback.then(|| url.port_or_known_default()).flatten()
    }

    pub fn load(path: &Path) -> anyhow::Result<Self> {
        let text = std::fs::read_to_string(path)
            .with_context(|| format!("read config {}", path.display()))?;
        Self::parse(&text).with_context(|| format!("invalid config {}", path.display()))
    }

    pub fn parse(text: &str) -> anyhow::Result<Self> {
        let value: serde_json::Value =
            jsonc_parser::parse_to_serde_value(text, &Default::default())
                .map_err(|error| anyhow::anyhow!("{error}"))?;
        let mut config: Self = serde_path_to_error::deserialize(value).map_err(|error| {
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

    /// The `storageCredentials` section in force: the configured one, else
    /// `shared`.
    pub fn storage(&self) -> StorageCredentialsConfig {
        self.storage_credentials.clone().unwrap_or_default()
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
        crate::token::hex(&Sha256::digest(bucket.as_bytes())[..16])
    }

    fn validate(&mut self) -> anyhow::Result<()> {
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
        if self.lease.ttl_seconds < 3 {
            bail!("lease.ttlSeconds: must be at least 3");
        }
        if self.celld.version.is_empty() {
            bail!("celld.version: must not be empty");
        }
        if self.celld.deploy_timeout_seconds == 0 {
            bail!("celld.deployTimeoutSeconds: must be greater than 0");
        }
        if self.roll_timeout_seconds == 0 {
            bail!("rollTimeoutSeconds: must be greater than 0");
        }
        if self.d1.migration_timeout_seconds == 0 {
            bail!("d1.migrationTimeoutSeconds: must be greater than 0");
        }
        if self.operator.max_body_bytes == 0 {
            bail!("operator.maxBodyBytes: must be greater than 0");
        }
        if self.celld.ltx_retention_seconds == Some(0) {
            bail!(
                "celld.ltxRetentionSeconds: must be greater than 0; leave it unset for no epoch GC"
            );
        }
        if self.celld.idle_evict_seconds == Some(0) {
            bail!(
                "celld.idleEvictSeconds: must be greater than 0; leave it unset for no idle eviction"
            );
        }
        if self.celld.max_resident_cells == Some(0) {
            bail!(
                "celld.maxResidentCells: must be greater than 0, or a Node admits no cell; leave it unset for no cap"
            );
        }
        if let Some(bytes) = self.celld.max_request_body_bytes
            && !(1..=MAX_REQUEST_BODY_BYTES).contains(&bytes)
        {
            bail!(
                "celld.maxRequestBodyBytes: must be between 1 and {MAX_REQUEST_BODY_BYTES} (celld's 1 GiB ceiling); got {bytes}"
            );
        }
        if !(1..=MAX_REQUEST_BODY_BYTES).contains(&self.limits.max_request_body_bytes) {
            bail!(
                "limits.maxRequestBodyBytes: must be between 1 and {MAX_REQUEST_BODY_BYTES}; got {}",
                self.limits.max_request_body_bytes
            );
        }
        let ports = self.celld.port_range;
        if ports.first == 0 || ports.first > ports.last {
            bail!(
                "celld.portRange: must name ports first through last, with 0 < first <= last; got {ports}"
            );
        }
        if ports.block_count() == 0 {
            bail!(
                "celld.portRange: must hold at least {BLOCK_PORTS} ports, one App's block; got {ports}"
            );
        }
        let listeners: Vec<(&str, SocketAddr)> = [
            ("api.listen", self.api.listen),
            (
                "public.pingap.listen",
                self.public.as_ref().map(|p| p.pingap.listen),
            ),
        ]
        .into_iter()
        .filter_map(|(field, listen)| Some((field, listen?)))
        .collect();
        for (i, &(field, listen)) in listeners.iter().enumerate() {
            if ports.contains(listen.port()) {
                bail!(
                    "celld.portRange: {ports} overlaps {field} ({listen}); Node ports must not collide with organismd's own listeners"
                );
            }
            // Port 0 picks a free port, so it never collides.
            let collides = |&&(_, other): &&(&str, SocketAddr)| {
                listen.port() != 0
                    && other.port() == listen.port()
                    && (other.ip() == listen.ip()
                        || other.ip().is_unspecified()
                        || listen.ip().is_unspecified())
            };
            if let Some((other_field, other)) = listeners[..i].iter().find(collides) {
                bail!(
                    "{field}: {listen} collides with {other_field} ({other}); each of organismd's listeners needs its own address"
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
        if let Some(public) = &mut self.public {
            public.validate()?;
        }
        if let Some(storage) = &self.storage_credentials {
            storage.validate(self.endpoint.as_deref())?;
            if storage.mode != StorageMode::Shared && self.secrets.is_none() {
                bail!(
                    "storageCredentials.mode: {} needs the secrets section, whose identity encrypts each App's credentials in the bucket",
                    serde_json::to_string(&storage.mode)
                        .unwrap_or_default()
                        .trim_matches('"')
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

#[derive(Clone, Debug, Deserialize)]
#[serde(default, rename_all = "camelCase", deny_unknown_fields)]
pub struct D1Config {
    pub migration_timeout_seconds: u64,
}

impl Default for D1Config {
    fn default() -> Self {
        Self {
            migration_timeout_seconds: 120,
        }
    }
}

#[derive(Clone, Debug, Deserialize)]
#[serde(default, rename_all = "camelCase", deny_unknown_fields)]
pub struct OperatorConfig {
    pub max_body_bytes: usize,
}

impl Default for OperatorConfig {
    fn default() -> Self {
        Self {
            max_body_bytes: 100 * 1024 * 1024,
        }
    }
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
        "celld": { "version": "0.6.3" },
        "budget": { "memoryMb": 4096, "placementWeight": 8 },
    }"#;

    #[test]
    fn parses_jsonc_with_defaults() {
        let config = Config::parse(VALID).unwrap();
        assert_eq!(config.bucket, "organism");
        assert_eq!(config.region, "us-east-1");
        assert_eq!(config.celld.version, "0.6.3");
        assert_eq!(config.celld.deploy_timeout_seconds, 600);
        assert_eq!(config.roll_timeout_seconds, 120);
        assert!(config.containers.docker_host.is_none());
        assert_eq!(config.limits.mode, LimitsMode::Cgroup);
        assert_eq!(
            Config::parse(&VALID.replace(
                "\"budget\"",
                "\"limits\": { \"mode\": \"none\" }, \"budget\""
            ))
            .unwrap()
            .limits
            .mode,
            LimitsMode::None
        );
    }

    #[test]
    fn refuses_unknown_limits_modes() {
        let config = VALID.replace(
            "\"budget\"",
            "\"limits\": { \"mode\": \"bestEffort\" }, \"budget\"",
        );
        assert!(Config::parse(&config).is_err());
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
                r#""budget""#,
                &format!(r#""rollTimeoutSeconds": {seconds}, "budget""#),
            )
        };
        assert_eq!(Config::parse(&with(5)).unwrap().roll_timeout_seconds, 5);
        let error = Config::parse(&with(0)).unwrap_err();
        assert!(
            error.to_string().starts_with("rollTimeoutSeconds: "),
            "{error}"
        );
    }

    #[test]
    fn checks_d1_migration_timeout_and_operator_body_limit() {
        let defaults = Config::parse(VALID).unwrap();
        assert_eq!(defaults.d1.migration_timeout_seconds, 120);
        assert_eq!(defaults.operator.max_body_bytes, 104_857_600);
        let with = |seconds, bytes| {
            VALID.replace(
            r#""budget""#,
            &format!(r#""d1": {{"migrationTimeoutSeconds": {seconds}}}, "operator": {{"maxBodyBytes": {bytes}}}, "budget""#),
        )
        };
        let config = Config::parse(&with(7, 4096)).unwrap();
        assert_eq!(config.d1.migration_timeout_seconds, 7);
        assert_eq!(config.operator.max_body_bytes, 4096);
        for (seconds, bytes, field) in [
            (0, 4096, "d1.migrationTimeoutSeconds"),
            (7, 0, "operator.maxBodyBytes"),
        ] {
            let error = Config::parse(&with(seconds, bytes)).unwrap_err();
            assert!(error.to_string().starts_with(field), "{error}");
        }
    }

    #[test]
    fn checks_the_ltx_retention() {
        let with = |seconds: u64| {
            VALID.replace(
                r#""version": "0.6.3""#,
                &format!(r#""version": "0.6.3", "ltxRetentionSeconds": {seconds}"#),
            )
        };
        assert_eq!(
            Config::parse(VALID).unwrap().celld.ltx_retention_seconds,
            None
        );
        assert_eq!(
            Config::parse(&with(86400))
                .unwrap()
                .celld
                .ltx_retention_seconds,
            Some(86400)
        );
        let error = Config::parse(&with(0)).unwrap_err();
        assert!(
            error.to_string().starts_with("celld.ltxRetentionSeconds: "),
            "{error}"
        );
    }

    #[test]
    fn checks_the_node_limits() {
        let with = |key: &str, value: u64| {
            VALID.replace(
                r#""version": "0.6.3""#,
                &format!(r#""version": "0.6.3", "{key}": {value}"#),
            )
        };
        let limits = Config::parse(VALID).unwrap().celld;
        assert_eq!(limits.idle_evict_seconds, None);
        assert_eq!(limits.max_resident_cells, None);
        assert_eq!(limits.max_request_body_bytes, None);
        assert!(limits.node_limits().is_empty());

        let limits = Config::parse(&with("idleEvictSeconds", 600)).unwrap().celld;
        assert_eq!(limits.idle_evict_seconds, Some(600));
        assert_eq!(
            limits.node_limits(),
            vec![(crate::celld::IDLE_EVICT_ENV, "600".to_string())]
        );
        let limits = Config::parse(&with("maxResidentCells", 1000))
            .unwrap()
            .celld;
        assert_eq!(limits.max_resident_cells, Some(1000));
        assert_eq!(
            limits.node_limits(),
            vec![(crate::celld::MAX_RESIDENT_CELLS_ENV, "1000".to_string())]
        );
        for bytes in [1, MAX_REQUEST_BODY_BYTES] {
            let limits = Config::parse(&with("maxRequestBodyBytes", bytes))
                .unwrap()
                .celld;
            assert_eq!(limits.max_request_body_bytes, Some(bytes));
            assert_eq!(
                limits.node_limits(),
                vec![(crate::celld::MAX_REQUEST_BODY_ENV, bytes.to_string())]
            );
        }

        for (key, value) in [
            ("idleEvictSeconds", 0),
            ("maxResidentCells", 0),
            ("maxRequestBodyBytes", 0),
            ("maxRequestBodyBytes", MAX_REQUEST_BODY_BYTES + 1),
        ] {
            let error = Config::parse(&with(key, value)).unwrap_err();
            assert!(
                error.to_string().starts_with(&format!("celld.{key}: ")),
                "{key} {value}: {error}"
            );
        }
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
    fn checks_the_public_settings() {
        let with = |public: &str, extra: &str| {
            VALID.replace(
                "\"budget\"",
                &format!("\"public\": {public}, {extra}\"budget\""),
            )
        };
        let public = |domains: &str, listen: &str| {
            format!(
                r#"{{ "domains": {domains}, "tunnelTokenFile": "/run/tunnel-token", "pingap": {{ "listen": "{listen}" }} }}"#
            )
        };
        assert!(Config::parse(VALID).unwrap().public.is_none());
        let config = Config::parse(&with(
            &public(
                r#"["Apps.Example.com.", "example.net", "apps.example.com"]"#,
                "127.0.0.1:8080",
            ),
            "",
        ))
        .unwrap();
        let section = config.public.unwrap();
        assert_eq!(section.domains, ["apps.example.com", "example.net"]);
        assert_eq!(section.tunnel_token_file, Path::new("/run/tunnel-token"));
        assert_eq!(section.pingap.listen.port(), 8080);
        for (public, extra, message) in [
            (public("[]", "127.0.0.1:8080"), "", "public.domains: "),
            (public(r#"["com"]"#, "127.0.0.1:8080"), "", "public.domains: "),
            (public(r#"["exa_mple.com"]"#, "127.0.0.1:8080"), "", "public.domains: "),
            (public(r#"["-a.example.com"]"#, "127.0.0.1:8080"), "", "public.domains: "),
            (public(r#"["a..example.com"]"#, "127.0.0.1:8080"), "", "public.domains: "),
            (public(r#"["example.com"]"#, "0.0.0.0:8080"), "", "public.pingap.listen: "),
            (public(r#"["example.com"]"#, "192.0.2.1:8080"), "", "public.pingap.listen: "),
            (public(r#"["example.com"]"#, "127.0.0.1:0"), "", "public.pingap.listen: "),
            (
                public(r#"["example.com"]"#, "127.0.0.1:20000"),
                "",
                "celld.portRange: 20000-29999 overlaps public.pingap.listen",
            ),
            (
                public(r#"["example.com"]"#, "127.0.0.1:7000"),
                r#""api": { "listen": "0.0.0.0:7000" }, "#,
                "public.pingap.listen: 127.0.0.1:7000 collides with api.listen",
            ),
            (
                r#"{ "domains": ["example.com"], "tunnelTokenFile": "", "pingap": { "listen": "127.0.0.1:8080" } }"#.to_string(),
                "",
                "public.tunnelTokenFile: ",
            ),
            (
                r#"{ "domains": ["example.com"], "pingap": { "listen": "127.0.0.1:8080" } }"#.to_string(),
                "",
                "missing field `tunnelTokenFile`",
            ),
        ] {
            let error = Config::parse(&with(&public, extra)).unwrap_err().to_string();
            assert!(error.contains(message), "{public} {extra}: {error}");
        }
        // Another loopback address may share the port.
        Config::parse(&with(
            &public(r#"["example.com"]"#, "127.0.0.1:7000"),
            r#""api": { "listen": "127.0.0.2:7000" }, "#,
        ))
        .unwrap();
    }

    #[test]
    fn checks_public_hostnames() {
        let config = Config::parse(&VALID.replace(
            "\"budget\"",
            r#""public": { "domains": ["example.com", "apps.example.net"], "tunnelTokenFile": "token", "pingap": { "listen": "127.0.0.1:8080" } }, "budget""#,
        ))
        .unwrap();
        let public = config.public.unwrap();
        let app = |name: &str, hostname: Option<&str>| crate::app::App {
            name: name.to_string(),
            owner: None,
            memory_mb: None,
            placement_weight: None,
            env: Default::default(),
            tailscale: None,
            worker_services: Vec::new(),
            public: Some(crate::app::AppPublic {
                hostname: hostname.map(str::to_string),
            }),
        };
        assert_eq!(
            public.hostname(&app("shop", None)).as_deref(),
            Some("shop.example.com")
        );
        assert_eq!(
            public
                .hostname(&app("shop", Some("store.apps.example.net")))
                .as_deref(),
            Some("store.apps.example.net")
        );
        assert_eq!(
            public.hostname(&crate::app::App {
                public: None,
                ..app("shop", None)
            }),
            None
        );
        for hostname in ["shop.example.com", "a.apps.example.net"] {
            assert_eq!(public.check_hostname(hostname), Ok(()), "{hostname}");
        }
        for hostname in [
            "example.com",
            "apps.example.net",
            "a.b.example.com",
            "shop.example.org",
            "shopexample.com",
            "x.example.net",
        ] {
            let error = public.check_hostname(hostname).unwrap_err();
            assert!(error.starts_with("public.hostname: "), "{error}");
        }
    }

    #[test]
    fn normalizes_dns_names() {
        assert_eq!(
            dns_name("Shop.Example.COM.").as_deref(),
            Some("shop.example.com")
        );
        assert_eq!(dns_name("a-1.b").as_deref(), Some("a-1.b"));
        let long = format!("{}.com", vec!["a".repeat(63); 4].join("."));
        for name in [
            "",
            ".",
            "a..b",
            "-a.b",
            "a-.b",
            "a_b.c",
            "a b.c",
            &"a".repeat(64),
            &long,
        ] {
            assert_eq!(dns_name(name), None, "{name}");
        }
    }

    #[test]
    fn refuses_the_retired_secrets_listener() {
        let config = VALID.replace(
            "\"budget\"",
            r#""secrets": {"listen": "127.0.0.1:7443"}, "budget""#,
        );
        assert!(
            Config::parse(&config)
                .unwrap_err()
                .to_string()
                .contains("unknown field `listen`")
        );
    }

    #[test]
    fn reads_the_secrets_identity_file_path() {
        let secrets = |section: &str| {
            let text = VALID.replace("\"budget\"", &format!("\"secrets\": {section}, \"budget\""));
            Config::parse(&text).unwrap().secrets.unwrap()
        };
        let configured = secrets(r#"{ "identityFile": "/etc/organism/identity" }"#);
        assert_eq!(
            configured.identity_file.as_deref(),
            Some(Path::new("/etc/organism/identity"))
        );
        assert_eq!(secrets("{}").identity_file, None);
    }

    #[test]
    fn reads_the_storage_credentials_mode() {
        let with = |section: &str| {
            VALID.replace(
                "\"budget\"",
                &format!("\"storageCredentials\": {section}, \"secrets\": {{}}, \"budget\""),
            )
        };
        assert_eq!(Config::parse(VALID).unwrap().storage_credentials, None);
        let shared = Config::parse(&with(r#"{ "mode": "shared" }"#)).unwrap();
        assert_eq!(
            shared.storage_credentials.unwrap().mode,
            StorageMode::Shared
        );
        let prefix = Config::parse(&with(
            r#"{ "mode": "prefix", "backend": "minio", "adminAccessKeyId": "admin", "adminSecretKeyFile": "/run/admin-secret" }"#,
        ))
        .unwrap()
        .storage_credentials
        .unwrap();
        assert_eq!(prefix.mode, StorageMode::Prefix);
        assert_eq!(prefix.backend, Some(StorageBackend::Minio));
        assert_eq!(prefix.admin_access_key_id.as_deref(), Some("admin"));
        assert_eq!(
            prefix.admin_secret_key_file.as_deref(),
            Some(Path::new("/run/admin-secret"))
        );
        let r2 = Config::parse(&with(
            r#"{ "mode": "bucketPerApp", "backend": "r2", "accountId": "acct", "apiTokenFile": "/run/cf-token" }"#,
        ))
        .unwrap()
        .storage_credentials
        .unwrap();
        assert_eq!(r2.mode, StorageMode::BucketPerApp);
        assert_eq!(r2.backend, Some(StorageBackend::R2));
        assert_eq!(r2.account_id.as_deref(), Some("acct"));
        assert_eq!(
            r2.api_token_file.as_deref(),
            Some(Path::new("/run/cf-token"))
        );
        for (section, message) in [
            (
                r#"{ "mode": "bucketPerApp", "backend": "minio" }"#,
                "storageCredentials.backend: bucketPerApp",
            ),
            (
                r#"{ "mode": "bucketPerApp" }"#,
                "storageCredentials.backend: ",
            ),
            (
                r#"{ "mode": "prefix", "backend": "r2", "accountId": "acct", "apiTokenFile": "/run/t" }"#,
                "storageCredentials.backend: r2",
            ),
            (
                r#"{ "mode": "bucketPerApp", "backend": "r2", "apiTokenFile": "/run/t" }"#,
                "storageCredentials.accountId: ",
            ),
            (
                r#"{ "mode": "bucketPerApp", "backend": "r2", "accountId": "acct" }"#,
                "storageCredentials.apiTokenFile: ",
            ),
            (
                r#"{ "mode": "prefix", "backend": "minio", "accountId": "acct" }"#,
                "storageCredentials.accountId: ",
            ),
            (
                r#"{ "mode": "bucketPerApp", "backend": "r2", "accountId": "acct", "apiTokenFile": "/run/t", "adminAccessKeyId": "a", "adminSecretKeyFile": "/run/s" }"#,
                "storageCredentials.adminAccessKeyId: ",
            ),
            (r#"{ "mode": "prefix" }"#, "storageCredentials.backend: "),
            (
                r#"{ "mode": "shared", "backend": "minio" }"#,
                "storageCredentials.backend: ",
            ),
            (
                r#"{ "mode": "prefix", "backend": "minio", "adminAccessKeyId": "admin" }"#,
                "storageCredentials.adminSecretKeyFile: ",
            ),
            (
                r#"{ "mode": "prefix", "backend": "minio", "adminSecretKeyFile": "/run/s" }"#,
                "storageCredentials.adminAccessKeyId: ",
            ),
            (
                r#"{ "mode": "prefix", "backend": "nope" }"#,
                "unknown variant",
            ),
            (
                r#"{ "mode": "shared", "adminSecret": "x" }"#,
                "unknown field",
            ),
        ] {
            let error = Config::parse(&with(section)).unwrap_err().to_string();
            assert!(error.contains(message), "{section}: {error}");
        }
        let error = Config::parse(
            &with(r#"{ "mode": "prefix", "backend": "minio" }"#)
                .replace(r#""endpoint": "http://127.0.0.1:9000","#, ""),
        )
        .unwrap_err()
        .to_string();
        assert!(error.starts_with("storageCredentials.backend: "), "{error}");
        let seaweedfs = r#"{ "mode": "prefix", "backend": "seaweedfs" }"#;
        assert_eq!(
            Config::parse(&with(seaweedfs))
                .unwrap()
                .storage_credentials
                .unwrap()
                .backend,
            Some(StorageBackend::Seaweedfs)
        );
        let error =
            Config::parse(&with(seaweedfs).replace(r#""endpoint": "http://127.0.0.1:9000","#, ""))
                .unwrap_err()
                .to_string();
        assert!(
            error.starts_with("storageCredentials.backend: seaweedfs needs endpoint"),
            "{error}"
        );
        // Issued credentials are kept encrypted to the secrets identity.
        let error = Config::parse(&VALID.replace(
            "\"budget\"",
            r#""storageCredentials": { "mode": "prefix", "backend": "minio" }, "budget""#,
        ))
        .unwrap_err()
        .to_string();
        assert!(
            error.starts_with("storageCredentials.mode: prefix needs the secrets section"),
            "{error}"
        );
    }

    #[test]
    fn reads_the_aws_storage_backend_without_an_endpoint() {
        // IAM issues the credentials, so AWS S3 needs no endpoint.
        let config = VALID
            .replace(r#""endpoint": "http://127.0.0.1:9000","#, "")
            .replace(
                "\"budget\"",
                r#""storageCredentials": { "mode": "prefix", "backend": "aws" }, "secrets": {}, "budget""#,
            );
        let settings = Config::parse(&config).unwrap().storage_credentials.unwrap();
        assert_eq!(settings.backend, Some(StorageBackend::Aws));
    }

    #[test]
    fn checks_the_node_port_range() {
        let config = Config::parse(VALID).unwrap();
        assert_eq!(config.celld.port_range, PortRange::default());
        let with = |range: &str, extra: &str| {
            VALID
                .replace(
                    r#""version": "0.6.3""#,
                    &format!(r#""version": "0.6.3", "portRange": {range}"#),
                )
                .replace("\"budget\"", &format!("{extra}\"budget\""))
        };
        let config = Config::parse(&with(r#"{ "first": 40000, "last": 40003 }"#, "")).unwrap();
        assert_eq!(
            config.celld.port_range,
            PortRange {
                first: 40000,
                last: 40003
            }
        );
        for (range, extra, message) in [
            (r#"{ "first": 0, "last": 10 }"#, "", "0 < first <= last"),
            (r#"{ "first": 30, "last": 20 }"#, "", "0 < first <= last"),
            (
                r#"{ "first": 40000, "last": 40002 }"#,
                "",
                "at least 4 ports",
            ),
            (
                r#"{ "first": 7000, "last": 7999 }"#,
                r#""api": { "listen": "127.0.0.1:7000" }, "#,
                "overlaps api.listen",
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
    fn splits_a_port_range_into_blocks() {
        // Three whole blocks; 22 and 23 go unused.
        let range = PortRange {
            first: 10,
            last: 23,
        };
        let walk = |start| range.blocks_from(start).collect::<Vec<_>>();
        assert_eq!(walk(10), [10, 14, 18]);
        assert_eq!(walk(17), [14, 18, 10]);
        assert_eq!(walk(21), [18, 10, 14]);
        assert_eq!(walk(22), [10, 14, 18]);
        assert_eq!(walk(9), [10, 14, 18]);
        assert_eq!(range.block_of(10), Some(10));
        assert_eq!(range.block_of(13), Some(10));
        assert_eq!(range.block_of(20), Some(18));
        assert_eq!(range.block_of(22), None);
        assert_eq!(range.block_of(9), None);
        let full = PortRange {
            first: 65532,
            last: 65535,
        };
        assert_eq!(full.blocks_from(65535).collect::<Vec<_>>(), [65532]);
        assert_eq!(full.block_of(65535), Some(65532));
    }
}
