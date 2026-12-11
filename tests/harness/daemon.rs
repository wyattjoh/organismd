//! Runs a real organismd (`organismctl daemon`) against a test bucket and
//! talks to it the way organismctl does: HTTP/JSON over its Unix socket.

use std::io::{BufRead, BufReader, Read, Write};
use std::net::{SocketAddr, TcpStream};
use std::os::unix::fs::{DirBuilderExt as _, OpenOptionsExt as _, PermissionsExt as _};
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, ExitStatus, Output, Stdio};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use serde_json::{Value, json};
use tempfile::TempDir;

use super::{CELLD_VERSION, Harness, TestBucket, signal, wait_until};

const ORGANISMCTL: &str = env!("CARGO_BIN_EXE_organismctl");
const READY_TIMEOUT: Duration = Duration::from_secs(30);
/// Longer than organismd's own drain grace, so a slow drain still finishes.
const STOP_TIMEOUT: Duration = Duration::from_secs(90);
const REQUEST_TIMEOUT: Duration = Duration::from_secs(120);

/// The parts of the daemon config a test can vary.
pub struct DaemonConfig {
    pub celld_version: String,
    /// Override the host budget for tests of a specific budget boundary.
    pub budget_memory_mb: Option<u64>,
    /// Override the host placement budget for many-App benchmarks.
    pub budget_placement_weight: Option<u64>,
    /// API read timeout; benchmarks can fail promptly on stuck setup requests.
    pub request_timeout: Option<Duration>,
    /// The mode of the directory holding the API socket.
    pub socket_dir_mode: u32,
    /// The Bucket lease's TTL; unset keeps organismd's default.
    pub lease_ttl_seconds: Option<u64>,
    /// The bucket endpoint, such as a [`super::Proxy`]'s; unset means SeaweedFS.
    pub endpoint: Option<String>,
    /// Also serve the API on a loopback TCP port, requiring this bearer token.
    pub api_token: Option<String>,
    /// Broker secrets on a loopback port, with this age identity, written to
    /// a 0600 file that `secrets.identityFile` names.
    pub secrets_identity: Option<String>,
    /// Pass the identity file as the systemd credential in
    /// `$CREDENTIALS_DIRECTORY` rather than as `secrets.identityFile`.
    pub secrets_identity_credential: bool,
    /// The broker's address; unset picks a free port. Pin it across a
    /// restart, as Deployments carry the broker's URL. Set without
    /// `secrets_identity`, it configures a broker whose identity file is
    /// missing.
    pub secrets_listen: Option<String>,
    /// Further variables in organismd's own environment.
    pub env: Vec<(String, String)>,
    /// The config's `containers` section; unset leaves it out.
    pub containers: Option<Value>,
    /// `celld.deployTimeoutSeconds`; unset keeps organismd's default.
    pub deploy_timeout_seconds: Option<u64>,
    /// `celld.rollTimeoutSeconds`; unset keeps organismd's default.
    pub roll_timeout_seconds: Option<u64>,
    /// `celld.ltxRetentionSeconds`; unset leaves it out.
    pub ltx_retention_seconds: Option<u64>,
    /// `celld.idleEvictSeconds`; unset leaves it out.
    pub idle_evict_seconds: Option<u64>,
    /// `celld.maxResidentCells`; unset leaves it out.
    pub max_resident_cells: Option<u64>,
    /// `celld.maxRequestBodyBytes`; unset leaves it out.
    pub max_request_body_bytes: Option<u64>,
    /// `celld.portRange` as its first and last port; unset takes
    /// [`super::daemon_port_range`], else organismd's default.
    pub port_range: Option<(u16, u16)>,
    /// Also append organismd's log lines to this file, for a process other
    /// than the test, such as the Alchemy stack tests, to read.
    pub log_file: Option<PathBuf>,
    /// The config's `tailscale` section; unset leaves it out.
    pub tailscale: Option<Value>,
    /// The config's `public` section; unset leaves it out.
    pub public: Option<Value>,
    /// `sandbox.mode`; unset takes [`super::sandbox_mode`].
    pub sandbox: Option<String>,
    /// `limits.mode`; integration daemons default to `none` so test processes
    /// run under the CI/container's existing resource policy.
    pub limits_mode: String,
    /// `sandbox.readPaths`.
    pub sandbox_read_paths: Vec<PathBuf>,
    /// `sandbox.apiApps`.
    pub sandbox_api_apps: Vec<String>,
    /// The data directory; unset gives each daemon a fresh one. Pin it
    /// across a restart to keep Node and tailnet state.
    pub data_dir: Option<PathBuf>,
    /// The config's `storageCredentials` section, `shared` by default,
    /// since organismd refuses a fresh install that leaves it unset;
    /// `None` leaves it out.
    pub storage_credentials: Option<Value>,
}

impl Default for DaemonConfig {
    fn default() -> Self {
        Self {
            celld_version: CELLD_VERSION.to_string(),
            budget_memory_mb: None,
            budget_placement_weight: None,
            request_timeout: None,
            socket_dir_mode: 0o700,
            lease_ttl_seconds: None,
            endpoint: None,
            api_token: None,
            secrets_identity: None,
            secrets_identity_credential: false,
            secrets_listen: None,
            env: Vec::new(),
            containers: None,
            deploy_timeout_seconds: None,
            roll_timeout_seconds: None,
            ltx_retention_seconds: None,
            idle_evict_seconds: None,
            max_resident_cells: None,
            max_request_body_bytes: None,
            port_range: None,
            log_file: None,
            tailscale: None,
            public: None,
            sandbox: None,
            limits_mode: "none".to_string(),
            sandbox_read_paths: Vec::new(),
            sandbox_api_apps: Vec::new(),
            data_dir: None,
            storage_credentials: Some(json!({ "mode": "shared" })),
        }
    }
}

const REMOTE_ANNOUNCEMENT: &str = "organismd: remote API listening on ";
const BROKER_ANNOUNCEMENT: &str = "organismd: secret broker listening on ";

pub struct Daemon {
    child: Child,
    pub socket: PathBuf,
    pub data_dir: PathBuf,
    /// The TCP API's address, when [`DaemonConfig::api_token`] asked for one.
    pub remote: Option<SocketAddr>,
    /// The secrets endpoint's address, when
    /// [`DaemonConfig::secrets_identity`] asked for one.
    pub broker: Option<SocketAddr>,
    logs: Arc<Mutex<String>>,
    request_timeout: Duration,
    exit: Option<ExitStatus>,
    _dir: TempDir,
}

impl Harness {
    /// Starts organismd on `bucket` and waits until its API answers.
    pub fn daemon(&self, bucket: &TestBucket) -> Daemon {
        self.daemon_with(bucket, DaemonConfig::default())
    }

    pub fn daemon_with(&self, bucket: &TestBucket, config: DaemonConfig) -> Daemon {
        let dir = TempDir::new().expect("create the daemon's temp dir");
        let mut command = self.daemon_command(bucket, &config, dir.path());
        let mut child = command
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .expect("start organismctl daemon");
        let logs = Arc::new(Mutex::new(String::new()));
        let mirror = config.log_file.as_ref().map(|path| {
            let file = std::fs::OpenOptions::new()
                .create(true)
                .append(true)
                .open(path)
                .expect("open the daemon's log file");
            Arc::new(Mutex::new(file))
        });
        collect(child.stdout.take().unwrap(), logs.clone(), mirror.clone());
        collect(child.stderr.take().unwrap(), logs.clone(), mirror);
        let mut daemon = Daemon {
            child,
            socket: socket_path(dir.path()),
            data_dir: config
                .data_dir
                .clone()
                .unwrap_or_else(|| dir.path().join("data")),
            remote: None,
            broker: None,
            logs,
            request_timeout: config.request_timeout.unwrap_or(REQUEST_TIMEOUT),
            exit: None,
            _dir: dir,
        };
        wait_until("organismd to serve its API", READY_TIMEOUT, || {
            if let Some(status) = daemon.child.try_wait().unwrap() {
                panic!(
                    "organismd exited during startup ({status}):\n{}",
                    daemon.logs()
                );
            }
            UnixStream::connect(&daemon.socket).ok().map(|_| ())
        });
        if config.api_token.is_some() {
            daemon.remote = Some(wait_until(
                "organismd to serve its TCP API",
                READY_TIMEOUT,
                || announced(&daemon.logs(), REMOTE_ANNOUNCEMENT),
            ));
        }
        if config.secrets_identity.is_some() {
            daemon.broker = Some(wait_until(
                "organismd to serve its secret broker",
                READY_TIMEOUT,
                || announced(&daemon.logs(), BROKER_ANNOUNCEMENT),
            ));
        }
        daemon
    }

    /// Runs organismd with a config it is expected to refuse, returning its
    /// output once it exits.
    pub fn daemon_refusal(&self, bucket: &TestBucket, config: DaemonConfig) -> Output {
        let dir = TempDir::new().expect("create the daemon's temp dir");
        let mut child = self
            .daemon_command(bucket, &config, dir.path())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .expect("start organismctl daemon");
        let status = wait_until("organismd to exit", READY_TIMEOUT, || {
            child.try_wait().unwrap()
        });
        let mut output = Output {
            status,
            stdout: Vec::new(),
            stderr: Vec::new(),
        };
        child
            .stdout
            .take()
            .unwrap()
            .read_to_end(&mut output.stdout)
            .unwrap();
        child
            .stderr
            .take()
            .unwrap()
            .read_to_end(&mut output.stderr)
            .unwrap();
        output
    }

    /// Writes a config for `bucket` into `dir` and returns the command that
    /// starts organismd on it, with the bucket credentials in its environment.
    fn daemon_command(&self, bucket: &TestBucket, config: &DaemonConfig, dir: &Path) -> Command {
        let socket_dir = dir.join("run");
        std::fs::create_dir(&socket_dir).expect("create the socket dir");
        std::fs::set_permissions(
            &socket_dir,
            std::fs::Permissions::from_mode(config.socket_dir_mode),
        )
        .expect("set the socket dir mode");
        let path = dir.join("config.jsonc");
        let mut api = json!({ "socket": socket_path(dir) });
        if config.api_token.is_some() {
            api["listen"] = json!("127.0.0.1:0");
        }
        let mut body = json!({
            "bucket": bucket.name,
            "endpoint": config.endpoint.as_ref().unwrap_or(&self.store.endpoint),
            "region": self.store.region,
            "dataDir": config.data_dir.clone().unwrap_or_else(|| dir.join("data")),
            "api": api,
            "celld": { "version": config.celld_version },
            "budget": {
                "memoryMb": config.budget_memory_mb.unwrap_or_else(Harness::memory_budget_mb),
                "placementWeight": config.budget_placement_weight.unwrap_or(64),
            },
        });
        let credentials = dir.join("credentials");
        if config.secrets_identity.is_some() || config.secrets_listen.is_some() {
            let listen = config.secrets_listen.as_deref().unwrap_or("127.0.0.1:0");
            body["secrets"] = json!({ "listen": listen });
            let identity_file = credentials.join("organism-secrets-identity");
            if !config.secrets_identity_credential {
                body["secrets"]["identityFile"] = json!(identity_file);
            }
            std::fs::DirBuilder::new()
                .mode(0o700)
                .create(&credentials)
                .expect("create the credentials dir");
            if let Some(identity) = &config.secrets_identity {
                std::fs::OpenOptions::new()
                    .write(true)
                    .create_new(true)
                    .mode(0o600)
                    .open(&identity_file)
                    .and_then(|mut file| file.write_all(identity.as_bytes()))
                    .expect("write the secrets identity file");
            }
        }
        if let Some(containers) = &config.containers {
            body["containers"] = containers.clone();
        }
        if let Some(timeout) = config.deploy_timeout_seconds {
            body["celld"]["deployTimeoutSeconds"] = json!(timeout);
        }
        if let Some(timeout) = config.roll_timeout_seconds {
            body["celld"]["rollTimeoutSeconds"] = json!(timeout);
        }
        if let Some(seconds) = config.ltx_retention_seconds {
            body["celld"]["ltxRetentionSeconds"] = json!(seconds);
        }
        if let Some(seconds) = config.idle_evict_seconds {
            body["celld"]["idleEvictSeconds"] = json!(seconds);
        }
        if let Some(cells) = config.max_resident_cells {
            body["celld"]["maxResidentCells"] = json!(cells);
        }
        if let Some(bytes) = config.max_request_body_bytes {
            body["celld"]["maxRequestBodyBytes"] = json!(bytes);
        }
        if let Some((first, last)) = config.port_range.or_else(super::daemon_port_range) {
            body["celld"]["portRange"] = json!({ "first": first, "last": last });
        }
        if let Some(ttl) = config.lease_ttl_seconds {
            body["lease"] = json!({ "ttlSeconds": ttl });
        }
        if let Some(tailscale) = &config.tailscale {
            body["tailscale"] = tailscale.clone();
        }
        if let Some(public) = &config.public {
            body["public"] = public.clone();
        }
        if let Some(storage) = &config.storage_credentials {
            body["storageCredentials"] = storage.clone();
        }
        body["sandbox"] = json!({
            "mode": config.sandbox.clone().unwrap_or_else(super::sandbox_mode),
            "readPaths": config.sandbox_read_paths,
            "apiApps": config.sandbox_api_apps,
        });
        body["limits"] = json!({ "mode": config.limits_mode });
        let text = format!("// Written by the integration harness.\n{body:#}\n");
        std::fs::write(&path, text).expect("write the daemon config");

        let mut command = Command::new(ORGANISMCTL);
        command
            .args(["daemon", "--config"])
            .arg(&path)
            .env("AWS_ACCESS_KEY_ID", &self.store.access_key)
            .env("AWS_SECRET_ACCESS_KEY", &self.store.secret_key)
            .env_remove("ORGANISM_API_TOKEN")
            .env_remove("ORGANISM_SECRETS_IDENTITY")
            .env_remove("ORGANISM_TAILSCALE_CLIENT_SECRET")
            .env_remove("CREDENTIALS_DIRECTORY")
            .stdin(Stdio::null());
        if let Some(token) = &config.api_token {
            command.env("ORGANISM_API_TOKEN", token);
        }
        if config.secrets_identity_credential {
            command.env("CREDENTIALS_DIRECTORY", &credentials);
        }
        command.envs(config.env.iter().map(|(key, value)| (key, value)));
        command
    }
}

impl Daemon {
    /// Sends one request to the API and returns the status and JSON body
    /// (`Null` when the body is empty).
    pub fn request(&self, method: &str, path: &str, body: Option<Value>) -> (u16, Value) {
        let stream = UnixStream::connect(&self.socket).expect("connect to organismd");
        stream.set_read_timeout(Some(self.request_timeout)).unwrap();
        exchange(stream, method, path, "", body)
    }

    /// Like [`Daemon::request`], with a raw `application/octet-stream` body.
    pub fn request_bytes(&self, method: &str, path: &str, body: &[u8]) -> (u16, Value) {
        let stream = UnixStream::connect(&self.socket).expect("connect to organismd");
        stream.set_read_timeout(Some(self.request_timeout)).unwrap();
        exchange_bytes(
            stream,
            method,
            path,
            "Content-Type: application/octet-stream\r\n",
            body,
        )
    }

    /// Like [`Daemon::request`], with extra `(name, value)` headers.
    pub fn request_with(
        &self,
        method: &str,
        path: &str,
        headers: &[(&str, &str)],
        body: Option<Value>,
    ) -> (u16, Value) {
        let stream = UnixStream::connect(&self.socket).expect("connect to organismd");
        stream.set_read_timeout(Some(self.request_timeout)).unwrap();
        let headers: String = headers
            .iter()
            .map(|(name, value)| format!("{name}: {value}\r\n"))
            .collect();
        exchange(stream, method, path, &headers, body)
    }

    /// Sends one request to the TCP API, with `token` as the bearer token
    /// when given.
    pub fn remote_request(
        &self,
        method: &str,
        path: &str,
        token: Option<&str>,
        body: Option<Value>,
    ) -> (u16, Value) {
        self.remote_request_with(method, path, token, &[], body)
    }

    /// Like [`Daemon::remote_request`], with extra `(name, value)` headers,
    /// such as a Stack lease's.
    pub fn remote_request_with(
        &self,
        method: &str,
        path: &str,
        token: Option<&str>,
        headers: &[(&str, &str)],
        body: Option<Value>,
    ) -> (u16, Value) {
        let address = self.remote.expect("the daemon serves no TCP API");
        let stream = TcpStream::connect(address).expect("connect to organismd over TCP");
        stream.set_read_timeout(Some(self.request_timeout)).unwrap();
        let auth = token
            .map(|token| format!("Authorization: Bearer {token}\r\n"))
            .unwrap_or_default();
        let headers: String = headers
            .iter()
            .map(|(name, value)| format!("{name}: {value}\r\n"))
            .collect();
        exchange(stream, method, path, &format!("{auth}{headers}"), body)
    }

    /// Sends `GET path` to the secret broker, as a Worker would, with
    /// `token` as the bearer token when given.
    pub fn broker_request(&self, path: &str, token: Option<&str>) -> (u16, Value) {
        let address = self.broker.expect("the daemon brokers no secrets");
        let stream = TcpStream::connect(address).expect("connect to the secret broker");
        stream.set_read_timeout(Some(REQUEST_TIMEOUT)).unwrap();
        let auth = token
            .map(|token| format!("Authorization: Bearer {token}\r\n"))
            .unwrap_or_default();
        exchange(stream, "GET", path, &auth, None)
    }

    /// Creates the App `name` with no further settings and returns it.
    pub fn create_app(&self, name: &str) -> Value {
        self.create_app_with(json!({ "name": name }))
    }

    /// Creates an App from the `POST /apps` body `app` and returns it,
    /// failing the test unless organismd answers 201.
    pub fn create_app_with(&self, app: Value) -> Value {
        let (status, body) = self.request("POST", "/apps", Some(app.clone()));
        assert_eq!(status, 201, "create {app}: {body}\n{}", self.logs());
        body
    }

    /// Stages `artifact` (`POST /artifacts`) and returns its id.
    pub fn stage(&self, artifact: Value) -> String {
        let (status, body) = self.request("POST", "/artifacts", Some(artifact));
        assert_eq!(status, 201, "stage: {body}");
        body["id"].as_str().expect("the id is a string").to_string()
    }

    /// Commits the staged Artifact `artifact` to `app` as its one Worker,
    /// under the App's name and exposed nowhere, and returns organismd's
    /// answer, failing the test unless it is a 200.
    pub fn commit(&self, app: &str, artifact: &str) -> Value {
        let (status, body) = self.request(
            "POST",
            &format!("/apps/{app}/commit"),
            Some(only_worker(app, artifact)),
        );
        assert_eq!(status, 200, "commit: {body}\n{}", self.logs());
        body
    }

    /// Stages `artifact`, commits it to `app`, and returns the Version the
    /// Commit deployed.
    pub fn commit_artifact(&self, app: &str, artifact: Value) -> String {
        let id = self.stage(artifact);
        self.commit(app, &id)["version"]
            .as_str()
            .expect("the version is a string")
            .to_string()
    }

    /// Waits until organismd announces it has restored its Apps, which can
    /// be after its API is up.
    pub fn wait_restored(&self) {
        wait_until("organismd to restore its Apps", READY_TIMEOUT, || {
            self.logs()
                .lines()
                .any(|line| line.starts_with("organismd: celld ") && line.contains(" on bucket "))
                .then_some(())
        })
    }

    /// The loopback address of the App's Node, from the public port
    /// `GET /apps/{name}` reports: what an external ingress, or the App's
    /// Tailscale Service, proxies to.
    pub fn app_address(&self, app: &str) -> String {
        self.wait_restored();
        let (status, body) = self.request("GET", &format!("/apps/{app}"), None);
        assert_eq!(status, 200, "get App {app}: {body}");
        let port = body["port"].as_u64().expect("the App reports its port");
        format!("127.0.0.1:{port}")
    }

    /// Sends `GET path` to the App's Node on its reported port and returns
    /// the status and body.
    pub fn app_get(&self, app: &str, path: &str) -> (u16, String) {
        http_get(&self.app_address(app), path)
    }

    /// Runs `organismctl` against this daemon's socket.
    pub fn organismctl(&self, args: &[&str]) -> Output {
        Command::new(ORGANISMCTL)
            .args(args)
            .env("ORGANISM_SOCKET", &self.socket)
            .output()
            .expect("run organismctl")
    }

    /// organismd's process id.
    pub fn pid(&self) -> u32 {
        self.child.id()
    }

    /// Everything organismd has written to stdout and stderr so far.
    pub fn logs(&self) -> String {
        self.logs.lock().unwrap().clone()
    }

    pub fn wait_for_log(&self, needle: &str, timeout: Duration) {
        let deadline = Instant::now() + timeout;
        while !self.logs().contains(needle) {
            assert!(
                Instant::now() < deadline,
                "organismd never logged {needle:?}:\n{}",
                self.logs()
            );
            thread::sleep(Duration::from_millis(200));
        }
    }

    /// Stops organismd with SIGTERM and waits for it to exit.
    pub fn stop(&mut self) -> ExitStatus {
        if let Some(status) = self.exit {
            return status;
        }
        signal(self.child.id(), libc::SIGTERM);
        let deadline = Instant::now() + STOP_TIMEOUT;
        let status = loop {
            if let Some(status) = self.child.try_wait().unwrap() {
                break status;
            }
            if Instant::now() >= deadline {
                let _ = self.child.kill();
                panic!("organismd did not stop after SIGTERM:\n{}", self.logs());
            }
            thread::sleep(Duration::from_millis(100));
        };
        self.exit = Some(status);
        status
    }
}

impl Daemon {
    /// Waits for organismd to exit on its own, failing the test after
    /// `timeout`.
    pub fn wait(&mut self, timeout: Duration) -> ExitStatus {
        let status = wait_until("organismd to exit", timeout, || {
            self.child.try_wait().unwrap()
        });
        self.exit = Some(status);
        status
    }

    /// Kills organismd with SIGKILL, as a crash would, and waits for it.
    pub fn kill(&mut self) -> ExitStatus {
        if let Some(status) = self.exit {
            return status;
        }
        self.child.kill().expect("kill organismd");
        let status = self.child.wait().expect("wait for organismd");
        self.exit = Some(status);
        status
    }
}

impl Drop for Daemon {
    fn drop(&mut self) {
        if self.exit.is_none() && !thread::panicking() {
            self.stop();
        } else if self.exit.is_none() {
            let _ = self.child.kill();
            let _ = self.child.wait();
        }
    }
}

/// Decodes a chunked HTTP/1.1 body, or `None` when it is malformed or cut
/// short.
fn dechunk(mut body: &str) -> Option<String> {
    let mut decoded = String::new();
    while let Some((size, rest)) = body.split_once("\r\n") {
        let size = usize::from_str_radix(size.trim(), 16).ok()?;
        if size == 0 {
            break;
        }
        decoded.push_str(rest.get(..size)?);
        body = rest.get(size + 2..)?;
    }
    Some(decoded)
}

/// Writes one HTTP/1.1 request with `headers` (each ending in CRLF) and
/// reads the whole response.
fn exchange(
    stream: impl Read + Write,
    method: &str,
    path: &str,
    headers: &str,
    body: Option<Value>,
) -> (u16, Value) {
    let body = body.map(|body| body.to_string()).unwrap_or_default();
    exchange_bytes(
        stream,
        method,
        path,
        &format!("{headers}Content-Type: application/json\r\n"),
        body.as_bytes(),
    )
}

/// Sends one request; `headers` include its content type.
fn exchange_bytes(
    mut stream: impl Read + Write,
    method: &str,
    path: &str,
    headers: &str,
    body: &[u8],
) -> (u16, Value) {
    write!(
        stream,
        "{method} {path} HTTP/1.1\r\nHost: organismd\r\nConnection: close\r\n{headers}Content-Length: {}\r\n\r\n",
        body.len()
    )
    .unwrap();
    stream.write_all(body).unwrap();
    let mut response = String::new();
    stream
        .read_to_string(&mut response)
        .expect("read the response");
    let (head, body) = response
        .split_once("\r\n\r\n")
        .unwrap_or_else(|| panic!("malformed response: {response:?}"));
    let status = head
        .split(' ')
        .nth(1)
        .and_then(|code| code.parse().ok())
        .unwrap_or_else(|| panic!("malformed status line: {head:?}"));
    let body = if body.is_empty() {
        Value::Null
    } else {
        serde_json::from_str(body).unwrap_or_else(|_| panic!("body is not JSON: {body:?}"))
    };
    (status, body)
}

/// The address organismd announced on the log line starting `prefix`.
fn announced(logs: &str, prefix: &str) -> Option<SocketAddr> {
    let line = logs.lines().find_map(|line| line.strip_prefix(prefix))?;
    line.trim().parse().ok()
}

fn socket_path(dir: &Path) -> PathBuf {
    dir.join("run/api.sock")
}

fn collect(
    stream: impl Read + Send + 'static,
    logs: Arc<Mutex<String>>,
    mirror: Option<Arc<Mutex<std::fs::File>>>,
) {
    thread::spawn(move || {
        for line in BufReader::new(stream).lines().map_while(Result::ok) {
            if let Some(file) = &mirror {
                writeln!(file.lock().unwrap(), "{line}").ok();
            }
            let mut logs = logs.lock().unwrap();
            logs.push_str(&line);
            logs.push('\n');
        }
    });
}

/// Sends `GET path` to `address` on a fresh connection and returns the
/// status and body.
pub fn http_get(address: &str, path: &str) -> (u16, String) {
    let response = try_http_get(address, address, path, Some(REQUEST_TIMEOUT))
        .unwrap_or_else(|error| panic!("GET {path} from {address}: {error}"));
    (response.status, response.body)
}

/// One HTTP/1.1 response, its body dechunked.
#[derive(Debug)]
pub struct HttpResponse {
    pub status: u16,
    /// The status line and headers.
    pub head: String,
    pub body: String,
}

impl HttpResponse {
    /// The value of the header `name`, matched case-insensitively.
    pub fn header(&self, name: &str) -> Option<&str> {
        self.head.lines().skip(1).find_map(|line| {
            let (header, value) = line.split_once(':')?;
            header.eq_ignore_ascii_case(name).then(|| value.trim())
        })
    }
}

/// Sends `GET path` with `host` as its Host header to `address` on a fresh
/// connection, waiting up to `timeout` (forever when `None`) for the whole
/// response. Fails when connecting, sending or reading fails, or the response
/// is malformed.
pub fn try_http_get(
    address: &str,
    host: &str,
    path: &str,
    timeout: Option<Duration>,
) -> std::io::Result<HttpResponse> {
    let mut stream = TcpStream::connect(address)?;
    stream.set_read_timeout(timeout)?;
    write!(
        stream,
        "GET {path} HTTP/1.1\r\nHost: {host}\r\nConnection: close\r\n\r\n"
    )?;
    let mut response = String::new();
    stream.read_to_string(&mut response)?;
    let malformed = || {
        std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            format!("malformed response: {response:?}"),
        )
    };
    let (head, body) = response.split_once("\r\n\r\n").ok_or_else(malformed)?;
    let status = head
        .split(' ')
        .nth(1)
        .and_then(|code| code.parse().ok())
        .ok_or_else(malformed)?;
    let body = if head
        .to_ascii_lowercase()
        .contains("transfer-encoding: chunked")
    {
        dechunk(body).ok_or_else(malformed)?
    } else {
        body.to_string()
    };
    Ok(HttpResponse {
        status,
        head: head.to_string(),
        body,
    })
}

/// The body of a Commit of `artifact` as the App `app`'s one Worker, under
/// the App's name and exposed nowhere.
pub fn only_worker(app: &str, artifact: &str) -> Value {
    json!({
        "workers": [{ "artifact": artifact, "script": app, "service": null, "public": null }],
        "defaultScript": app,
    })
}
