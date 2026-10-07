//! organismd's own tailnet node (ADR 0009): a `tailscaled` organismd spawns
//! and supervises in userspace networking, with its state under the data
//! directory and its LocalAPI on a private socket in a short runtime
//! directory. A node with no state joins with a single-use auth key minted
//! from the OAuth client secret in [`SECRET_ENV`]; the secret itself never
//! reaches `tailscaled`, the config, the bucket, logs, or status.
//!
//! `tailscaled` runs only while organismd holds the Bucket lease: the daemon
//! starts it after taking the lease, kills it with every Node when the fence
//! fires, and stops it after the Nodes drain on a clean stop.

use std::os::unix::ffi::OsStrExt as _;
use std::os::unix::fs::{DirBuilderExt as _, FileTypeExt as _, MetadataExt as _};
use std::path::{Path, PathBuf};
use std::process::{ExitStatus, Stdio};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use anyhow::{Context, bail};
use bytes::Bytes;
use hyper::Method;
use serde::{Deserialize, Serialize};
use serde_json::json;
use sha2::{Digest as _, Sha256};
use tokio::io::{AsyncBufReadExt as _, AsyncRead, BufReader};
use tokio::net::UnixStream;
use tokio::process::{Child, Command};
use tokio_util::sync::CancellationToken;

use crate::celld::INHERITED_ENV;
use crate::config::TailscaleConfig;
use crate::supervisor::backoff::Backoff;

/// The daemon's environment variable holding the OAuth client secret, with
/// the `auth_keys` and `services` scopes.
pub const SECRET_ENV: &str = "ORGANISM_TAILSCALE_CLIENT_SECRET";

/// The oldest `tailscaled` with the LocalAPI and Services support organismd
/// drives.
const MIN_VERSION: (u64, u64) = (1, 94);

/// The Host every LocalAPI request names; `tailscaled` refuses others.
const LOCALAPI_HOST: &str = "local-tailscaled.sock";

/// How long `tailscaled` may take to serve its LocalAPI after it starts.
const SOCKET_TIMEOUT: Duration = Duration::from_secs(30);
/// How long a joining node may take to reach `Running`.
const RUNNING_TIMEOUT: Duration = Duration::from_secs(60);
/// The bound on one LocalAPI request.
const LOCALAPI_TIMEOUT: Duration = Duration::from_secs(10);
/// The bound on reading the node's state for status.
const STATUS_TIMEOUT: Duration = Duration::from_secs(2);
/// How long a stopping `tailscaled` may take to exit before it is killed.
const STOP_GRACE: Duration = Duration::from_secs(10);
/// How long a minted auth key stays valid; it is used at once.
const KEY_EXPIRY_SECONDS: u64 = 300;

/// The OAuth client secret, kept out of `Debug` output.
#[derive(Clone)]
pub struct Secret(String);

impl std::fmt::Debug for Secret {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Secret(..)")
    }
}

/// The OAuth client secret from the daemon's environment, so it never sits
/// in the config file.
pub fn secret_from_env() -> anyhow::Result<Secret> {
    match std::env::var(SECRET_ENV) {
        Ok(secret) if !secret.trim().is_empty() => Ok(Secret(secret)),
        _ => bail!(
            "tailscale is configured, but the OAuth client secret is missing: set {SECRET_ENV} in organismd's environment"
        ),
    }
}

/// Refuses a `tailscaled` on PATH older than [`MIN_VERSION`], the way a
/// mismatched celld is refused.
pub fn check_version() -> anyhow::Result<()> {
    let output = std::process::Command::new("tailscaled")
        .arg("--version")
        .output()
        .context("run `tailscaled --version`; is tailscaled on PATH?")?;
    if !output.status.success() {
        bail!(
            "`tailscaled --version` failed ({}): {}",
            output.status,
            String::from_utf8_lossy(&output.stderr).trim()
        );
    }
    let stdout = String::from_utf8_lossy(&output.stdout);
    let found = stdout.split_whitespace().next().unwrap_or("");
    let (major, minor) = MIN_VERSION;
    match parse_version(found) {
        Some(version) if version >= MIN_VERSION => Ok(()),
        Some(_) => bail!(
            "tailscaled on PATH is version {found}, but organismd needs {major}.{minor} or newer; install a newer tailscaled"
        ),
        None => bail!("`tailscaled --version` printed no version organismd understands: {found:?}"),
    }
}

/// The major and minor of a version such as `1.102.4` or `1.94.0-t1234`.
fn parse_version(version: &str) -> Option<(u64, u64)> {
    let mut parts = version.split(['.', '-']);
    let major = parts.next()?.parse().ok()?;
    let minor = parts.next()?.parse().ok()?;
    Some((major, minor))
}

/// The LocalAPI socket for the Organism whose data directory is `data_dir`:
/// `organism-<hash>.sock` in `$XDG_RUNTIME_DIR`, else in `/tmp`. Never under
/// the data directory, whose depth could overflow `sun_path`; refused when
/// even this path would.
pub fn socket_path(data_dir: &Path) -> anyhow::Result<PathBuf> {
    let hash: String = Sha256::digest(data_dir.as_os_str().as_bytes())[..8]
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect();
    let dir = std::env::var_os("XDG_RUNTIME_DIR")
        .filter(|value| !value.is_empty())
        .map_or_else(|| PathBuf::from("/tmp"), PathBuf::from);
    let path = dir.join(format!("organism-{hash}.sock"));
    // SAFETY: sockaddr_un is plain old data, valid when zeroed.
    let address: libc::sockaddr_un = unsafe { std::mem::zeroed() };
    // One byte goes to the terminating NUL.
    let limit = address.sun_path.len() - 1;
    let length = path.as_os_str().len();
    if length > limit {
        bail!(
            "refusing the tailscaled socket {}: it is {length} bytes, but a Unix socket path may have at most {limit}; set XDG_RUNTIME_DIR to a shorter directory",
            path.display()
        );
    }
    Ok(path)
}

/// The node as status reports it.
#[derive(Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct TailscaleView {
    /// Whether organismd runs a tailnet node.
    pub enabled: bool,
    /// `tailscaled`'s backend state, such as `NeedsLogin` or `Running`, or
    /// `null` when it can't be read.
    pub state: Option<String>,
    /// The node's MagicDNS name, without the trailing dot.
    pub dns_name: Option<String>,
    /// The tailnet's MagicDNS suffix, kept from the last read.
    pub magic_dns_suffix: Option<String>,
    pub tags: Vec<String>,
    /// The running `tailscaled`'s process id.
    pub pid: Option<u32>,
    /// How often `tailscaled` exited on its own and was started again.
    pub restarts: u32,
    /// The latest join failure, exit, or read error.
    pub error: Option<String>,
}

impl TailscaleView {
    pub fn disabled() -> Self {
        Self {
            enabled: false,
            state: None,
            dns_name: None,
            magic_dns_suffix: None,
            tags: Vec::new(),
            pid: None,
            restarts: 0,
            error: None,
        }
    }
}

/// What organismd remembers between reads of the node.
#[derive(Default)]
struct Diagnostics {
    pid: Option<u32>,
    restarts: u32,
    error: Option<String>,
    magic_dns_suffix: Option<String>,
}

/// organismd's supervised `tailscaled`.
pub struct Tailscaled {
    config: TailscaleConfig,
    state_dir: PathBuf,
    local: LocalApi,
    api: Api,
    diagnostics: Mutex<Diagnostics>,
    /// Asks the supervision loop to stop `tailscaled` gracefully.
    stop: CancellationToken,
    /// Asks it to kill `tailscaled` at once.
    kill: CancellationToken,
    task: Mutex<Option<tokio::task::JoinHandle<()>>>,
}

impl Tailscaled {
    pub fn new(
        config: TailscaleConfig,
        data_dir: &Path,
        socket: PathBuf,
        secret: Secret,
    ) -> anyhow::Result<Self> {
        let http = reqwest::Client::builder()
            .timeout(Duration::from_secs(30))
            .build()
            .context("build the Tailscale API client")?;
        Ok(Self {
            api: Api {
                http,
                base: config.api_url.trim_end_matches('/').to_string(),
                secret,
            },
            config,
            state_dir: data_dir.join("tailscale"),
            local: LocalApi { socket },
            diagnostics: Mutex::default(),
            stop: CancellationToken::new(),
            kill: CancellationToken::new(),
            task: Mutex::new(None),
        })
    }

    /// Starts supervising `tailscaled`: it is spawned, joined, and started
    /// again with backoff whenever it exits on its own.
    pub fn start(self: &Arc<Self>) {
        let task = tokio::spawn(self.clone().supervise());
        *self.task.lock().unwrap() = Some(task);
    }

    /// Stops `tailscaled` gracefully and waits for it to exit.
    pub async fn stop(&self) {
        println!("organismd: stopping tailscaled");
        self.stop.cancel();
        self.join().await;
    }

    /// Kills `tailscaled` at once, for when organismd loses the bucket.
    pub async fn kill(&self) {
        self.kill.cancel();
        self.join().await;
    }

    async fn join(&self) {
        let task = self.task.lock().unwrap().take();
        if let Some(task) = task {
            let _ = task.await;
        }
    }

    /// The node as status reports it, read from `tailscaled` now.
    pub async fn view(&self) -> TailscaleView {
        let read = tokio::time::timeout(STATUS_TIMEOUT, self.local.status())
            .await
            .unwrap_or_else(|_| Err(anyhow::anyhow!("tailscaled didn't answer in time")));
        let mut diagnostics = self.diagnostics.lock().unwrap();
        let mut view = TailscaleView {
            enabled: true,
            state: None,
            dns_name: None,
            magic_dns_suffix: None,
            tags: Vec::new(),
            pid: diagnostics.pid,
            restarts: diagnostics.restarts,
            error: diagnostics.error.clone(),
        };
        match read {
            Ok(status) => {
                if !status.magic_dns_suffix.is_empty() {
                    diagnostics.magic_dns_suffix = Some(status.magic_dns_suffix.clone());
                }
                view.state = Some(status.backend_state);
                if let Some(node) = status.self_node {
                    let name = node.dns_name.trim_end_matches('.');
                    view.dns_name = (!name.is_empty()).then(|| name.to_string());
                    view.tags = node.tags.unwrap_or_default();
                }
            }
            Err(error) => {
                if view.error.is_none() {
                    view.error = Some(format!("{error:#}"));
                }
            }
        }
        view.magic_dns_suffix = diagnostics.magic_dns_suffix.clone();
        view
    }

    fn record_error(&self, error: Option<String>) {
        self.diagnostics.lock().unwrap().error = error;
    }

    async fn supervise(self: Arc<Self>) {
        let mut backoff = Backoff::default();
        loop {
            let started = Instant::now();
            let exit = match self.spawn() {
                Ok(child) => match self.run(child).await {
                    Some(status) => format!("tailscaled exited ({status})"),
                    None => return,
                },
                Err(error) => format!("{error:#}"),
            };
            let delay = backoff.delay(None, started.elapsed());
            eprintln!(
                "organismd: {exit}; starting it again in {}s",
                delay.as_secs_f64()
            );
            {
                let mut diagnostics = self.diagnostics.lock().unwrap();
                diagnostics.pid = None;
                diagnostics.restarts += 1;
                diagnostics.error = Some(exit);
            }
            tokio::select! {
                () = tokio::time::sleep(delay) => {}
                () = self.stop.cancelled() => return,
                () = self.kill.cancelled() => return,
            }
        }
    }

    /// Runs one `tailscaled` until it exits on its own, returning its exit
    /// status, or until it is stopped or killed, returning `None`.
    async fn run(&self, mut child: Child) -> Option<ExitStatus> {
        let pid = child.id();
        self.diagnostics.lock().unwrap().pid = pid;
        let joining = self.join_tailnet();
        tokio::pin!(joining);
        let mut joined = false;
        loop {
            tokio::select! {
                status = child.wait() => {
                    return Some(status.unwrap_or_else(|error| {
                        eprintln!("organismd: wait for tailscaled: {error}");
                        ExitStatus::default()
                    }));
                }
                () = &mut joining, if !joined => joined = true,
                () = self.kill.cancelled() => {
                    let _ = child.kill().await;
                    self.diagnostics.lock().unwrap().pid = None;
                    return None;
                }
                () = self.stop.cancelled() => {
                    terminate(&mut child).await;
                    self.diagnostics.lock().unwrap().pid = None;
                    println!("organismd: tailscaled stopped");
                    return None;
                }
            }
        }
    }

    fn spawn(&self) -> anyhow::Result<Child> {
        std::fs::DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(&self.state_dir)
            .with_context(|| format!("create {}", self.state_dir.display()))?;
        check_socket_owner(&self.local.socket, false)?;
        let mut command = Command::new("tailscaled");
        // None of organismd's credentials reach tailscaled. HOME is its own
        // state directory, so nothing it writes lands outside the data
        // directory.
        command.env_clear();
        for key in INHERITED_ENV.iter().filter(|key| **key != "HOME") {
            if let Some(value) = std::env::var_os(key) {
                command.env(key, value);
            }
        }
        command
            .env("HOME", &self.state_dir)
            .arg("--tun=userspace-networking")
            .arg(format!("--statedir={}", self.state_dir.display()))
            .arg(format!("--socket={}", self.local.socket.display()))
            .arg("--port=0")
            .arg("--no-logs-no-support")
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true);
        let mut child = command.spawn().context("start tailscaled")?;
        forward(child.stdout.take());
        forward(child.stderr.take());
        Ok(child)
    }

    /// Brings the node onto the tailnet, retrying with backoff until it is
    /// `Running`. A node with persisted state needs no key; one that needs a
    /// login gets a freshly minted one.
    async fn join_tailnet(&self) {
        let mut backoff = Backoff::default();
        loop {
            match self.try_join().await {
                Ok(()) => {
                    self.record_error(None);
                    return;
                }
                Err(error) => {
                    let delay = backoff.delay(None, Duration::ZERO);
                    let message = format!("join the tailnet: {error:#}");
                    eprintln!("organismd: {message}; retrying in {}s", delay.as_secs_f64());
                    self.record_error(Some(message));
                    tokio::time::sleep(delay).await;
                }
            }
        }
    }

    async fn try_join(&self) -> anyhow::Result<()> {
        let status = self.settled_status().await?;
        let prefs = json!({
            "WantRunning": true,
            "Hostname": self.config.hostname,
            "AdvertiseTags": self.config.tags,
        });
        match status.backend_state.as_str() {
            "Running" => return Ok(()),
            "Starting" => {}
            "NeedsLogin" => {
                let key = self.api.mint_key(&self.config).await?;
                // `start` alone leaves a node with no key in NeedsLogin;
                // `login-interactive` logs in with the key, as `tailscale up`
                // does.
                self.local
                    .post(
                        "/localapi/v0/start",
                        json!({ "AuthKey": key.0, "UpdatePrefs": prefs }),
                    )
                    .await?;
                self.local
                    .post("/localapi/v0/login-interactive", json!({}))
                    .await?;
                println!(
                    "organismd: joining the tailnet as {} with a single-use auth key",
                    self.config.hostname
                );
            }
            "Stopped" => {
                self.local
                    .post("/localapi/v0/start", json!({ "UpdatePrefs": prefs }))
                    .await?;
            }
            other => bail!("tailscaled is {other}"),
        }
        let deadline = Instant::now() + RUNNING_TIMEOUT;
        loop {
            let status = self.local.status().await?;
            if status.backend_state == "Running" {
                let name = status
                    .self_node
                    .map(|node| node.dns_name.trim_end_matches('.').to_string())
                    .unwrap_or_default();
                println!("organismd: on the tailnet as {name}");
                return Ok(());
            }
            if Instant::now() >= deadline {
                bail!(
                    "the node is still {} after {}s",
                    status.backend_state,
                    RUNNING_TIMEOUT.as_secs()
                );
            }
            tokio::time::sleep(Duration::from_millis(250)).await;
        }
    }

    /// The node's status once `tailscaled` serves its LocalAPI and has
    /// loaded its state.
    async fn settled_status(&self) -> anyhow::Result<LocalStatus> {
        let deadline = Instant::now() + SOCKET_TIMEOUT;
        loop {
            let status = self.local.status().await;
            match status {
                Ok(status) if status.backend_state != "NoState" => return Ok(status),
                Ok(_) | Err(_) if Instant::now() < deadline => {
                    tokio::time::sleep(Duration::from_millis(100)).await;
                }
                Ok(status) => bail!("tailscaled is still {}", status.backend_state),
                Err(error) => {
                    return Err(error.context(format!(
                        "tailscaled served no LocalAPI within {}s",
                        SOCKET_TIMEOUT.as_secs()
                    )));
                }
            }
        }
    }
}

/// SIGTERM, then SIGKILL if `tailscaled` outlives [`STOP_GRACE`].
async fn terminate(child: &mut Child) {
    if let Some(pid) = child.id() {
        // SAFETY: kill has no memory-safety preconditions, and the child
        // isn't reaped yet, so its pid is still its own.
        unsafe {
            libc::kill(pid as libc::pid_t, libc::SIGTERM);
        }
    }
    if tokio::time::timeout(STOP_GRACE, child.wait())
        .await
        .is_err()
    {
        let _ = child.kill().await;
    }
}

/// Copies `tailscaled`'s output into organismd's log, line by line.
fn forward(stream: Option<impl AsyncRead + Unpin + Send + 'static>) {
    let Some(stream) = stream else {
        return;
    };
    tokio::spawn(async move {
        let mut lines = BufReader::new(stream).lines();
        while let Ok(Some(line)) = lines.next_line().await {
            eprintln!("tailscaled: {line}");
        }
    });
}

/// Refuses a socket path another user holds: the socket may sit in a shared
/// directory such as `/tmp`, and organismd hands `tailscaled` auth keys.
/// With `required`, the socket must also exist.
fn check_socket_owner(path: &Path, required: bool) -> anyhow::Result<()> {
    let metadata = match std::fs::symlink_metadata(path) {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound && !required => {
            return Ok(());
        }
        Err(error) => {
            return Err(error).with_context(|| format!("inspect {}", path.display()));
        }
    };
    // SAFETY: getuid has no preconditions and cannot fail.
    let uid = unsafe { libc::getuid() };
    if metadata.uid() != uid {
        bail!(
            "refusing the tailscaled socket {}: it is owned by uid {}, not by organismd's uid {uid}",
            path.display(),
            metadata.uid()
        );
    }
    if !metadata.file_type().is_socket() {
        bail!(
            "refusing the tailscaled socket {}: it is not a socket",
            path.display()
        );
    }
    Ok(())
}

/// `tailscaled`'s LocalAPI on its private socket.
struct LocalApi {
    socket: PathBuf,
}

/// The parts of LocalAPI `GET /localapi/v0/status` organismd reads.
#[derive(Deserialize)]
#[serde(rename_all = "PascalCase")]
struct LocalStatus {
    backend_state: String,
    #[serde(rename = "Self", default)]
    self_node: Option<SelfNode>,
    #[serde(rename = "MagicDNSSuffix", default)]
    magic_dns_suffix: String,
}

#[derive(Deserialize)]
#[serde(rename_all = "PascalCase")]
struct SelfNode {
    #[serde(rename = "DNSName", default)]
    dns_name: String,
    #[serde(default)]
    tags: Option<Vec<String>>,
}

impl LocalApi {
    async fn status(&self) -> anyhow::Result<LocalStatus> {
        let body = self
            .request(Method::GET, "/localapi/v0/status", None)
            .await?;
        serde_json::from_slice(&body).context("decode tailscaled's status")
    }

    async fn post(&self, path: &str, body: serde_json::Value) -> anyhow::Result<Bytes> {
        self.request(Method::POST, path, Some(body.to_string().into()))
            .await
    }

    async fn request(
        &self,
        method: Method,
        path: &str,
        body: Option<Bytes>,
    ) -> anyhow::Result<Bytes> {
        check_socket_owner(&self.socket, true)?;
        let stream = UnixStream::connect(&self.socket)
            .await
            .with_context(|| format!("connect to tailscaled at {}", self.socket.display()))?;
        let (status, body) = tokio::time::timeout(
            LOCALAPI_TIMEOUT,
            crate::http::request(stream, method, LOCALAPI_HOST, path, body),
        )
        .await
        .with_context(|| format!("tailscaled didn't answer {path} in time"))??;
        if !status.is_success() {
            bail!(
                "tailscaled answered {status} to {path}: {}",
                String::from_utf8_lossy(&body).trim()
            );
        }
        Ok(body)
    }
}

/// The Tailscale REST API, reached with the OAuth client secret.
struct Api {
    http: reqwest::Client,
    base: String,
    secret: Secret,
}

#[derive(Deserialize)]
struct Token {
    access_token: String,
}

#[derive(Deserialize)]
struct Key {
    key: String,
}

impl Api {
    /// A single-use, pre-authorized auth key carrying the node's tags.
    async fn mint_key(&self, config: &TailscaleConfig) -> anyhow::Result<Secret> {
        // The client secret alone identifies the client; no client id.
        let form = format!(
            "client_secret={}",
            percent_encoding::utf8_percent_encode(
                &self.secret.0,
                percent_encoding::NON_ALPHANUMERIC
            )
        );
        let token: Token = self
            .send(
                "exchange the OAuth client secret for a token",
                self.http
                    .post(format!("{}/api/v2/oauth/token", self.base))
                    .header("Content-Type", "application/x-www-form-urlencoded")
                    .body(form),
            )
            .await?;
        let body = json!({
            "capabilities": {
                "devices": {
                    "create": {
                        "reusable": false,
                        "ephemeral": false,
                        "preauthorized": true,
                        "tags": config.tags,
                    }
                }
            },
            "expirySeconds": KEY_EXPIRY_SECONDS,
            "description": format!("organismd {}", config.hostname),
        });
        let key: Key = self
            .send(
                "mint an auth key",
                self.http
                    .post(format!("{}/api/v2/tailnet/-/keys", self.base))
                    .bearer_auth(token.access_token)
                    .header("Content-Type", "application/json")
                    .body(body.to_string()),
            )
            .await?;
        Ok(Secret(key.key))
    }

    async fn send<T: for<'de> Deserialize<'de>>(
        &self,
        what: &str,
        request: reqwest::RequestBuilder,
    ) -> anyhow::Result<T> {
        let response = request
            .send()
            .await
            .with_context(|| format!("{what}: reach the Tailscale API"))?;
        let status = response.status();
        let body = response
            .bytes()
            .await
            .with_context(|| format!("{what}: read the Tailscale API's answer"))?;
        if !status.is_success() {
            let text = String::from_utf8_lossy(&body);
            let text: String = text.trim().chars().take(500).collect();
            bail!("{what}: the Tailscale API answered {status}: {text}");
        }
        serde_json::from_slice(&body)
            .with_context(|| format!("{what}: decode the Tailscale API's answer"))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_release_and_unstable_versions() {
        assert_eq!(parse_version("1.102.4"), Some((1, 102)));
        assert_eq!(parse_version("1.94.0-t1234abcd"), Some((1, 94)));
        assert_eq!(parse_version("1"), None);
        assert_eq!(parse_version("v1.94"), None);
        assert!(parse_version("1.93.9").unwrap() < MIN_VERSION);
    }

    #[test]
    fn hashes_the_data_dir_into_a_short_socket_path() {
        let a = socket_path(Path::new("/a/very/deep/data/dir")).unwrap();
        let b = socket_path(Path::new("/another/data/dir")).unwrap();
        assert_ne!(a, b);
        let name = a.file_name().unwrap().to_str().unwrap();
        assert!(
            name.starts_with("organism-") && name.ends_with(".sock"),
            "{name}"
        );
        assert_eq!(name.len(), "organism-.sock".len() + 16);
    }
}
