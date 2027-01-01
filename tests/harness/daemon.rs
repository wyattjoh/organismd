//! Runs a real organismd (`organismctl daemon`) against a test bucket and
//! talks to it the way organismctl does: HTTP/JSON over its Unix socket.

use std::io::{BufRead, BufReader, Read, Write};
use std::net::{SocketAddr, TcpStream};
use std::os::unix::fs::{DirBuilderExt as _, OpenOptionsExt as _, PermissionsExt as _};
use std::os::unix::net::UnixStream;
use std::os::unix::process::CommandExt as _;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, ExitStatus, Output, Stdio};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use serde_json::{Value, json};
use tempfile::TempDir;

use super::{Harness, TestBucket, signal, wait_until};

const ORGANISMCTL: &str = env!("CARGO_BIN_EXE_organismctl");
const READY_TIMEOUT: Duration = Duration::from_secs(30);
/// Longer than organismd's own drain grace, so a slow drain still finishes.
const STOP_TIMEOUT: Duration = Duration::from_secs(90);
const REQUEST_TIMEOUT: Duration = Duration::from_secs(120);

/// The workerd release organismd runs on.
#[derive(Clone, Copy, Default, PartialEq, Eq)]
pub enum Workerd {
    /// The pinned one, on the test's PATH.
    #[default]
    Pinned,
    /// The last one that reads layout 1 (`nix/workerd-previous.nix`).
    Previous,
}

/// The parts of the daemon config a test can vary.
pub struct DaemonConfig {
    /// `Previous` puts that release first on PATH, ahead of one in `env`, and
    /// tells organismd to expect it.
    pub workerd: Workerd,
    /// Override the host budget for tests of a specific budget boundary.
    pub budget_memory_mb: Option<u64>,
    /// Enable only in a test-owned delegated Linux cgroup.
    pub limits_mode: Option<String>,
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
    /// Override the TCP listener's address (normally loopback with port zero).
    pub api_listen: Option<SocketAddr>,
    /// This age identity seals Commit bindings and State. The harness
    /// writes it to a 0600 file named by `secrets.identityFile`.
    pub secrets_identity: Option<String>,
    /// Pass the identity file as the systemd credential in
    /// `$CREDENTIALS_DIRECTORY` rather than as `secrets.identityFile`.
    pub secrets_identity_credential: bool,
    /// Further variables in organismd's own environment.
    pub env: Vec<(String, String)>,
    /// `rollTimeoutSeconds`; unset keeps organismd's default.
    pub roll_timeout_seconds: Option<u64>,
    /// `unreadyRestartSeconds`; unset keeps organismd's default.
    pub unready_restart_seconds: Option<u64>,
    /// `d1.migrationTimeoutSeconds`; unset keeps organismd's default.
    pub migration_timeout_seconds: Option<u64>,
    /// `limits.maxRequestBodyBytes`; unset leaves the workerd router's default.
    pub router_body_limit: Option<u64>,
    /// `operator.maxBodyBytes`; unset keeps the Operator default.
    pub operator_body_limit: Option<u64>,
    /// `portRange` as its first and last port; unset takes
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
    /// `sandbox.readPaths`.
    pub sandbox_read_paths: Vec<PathBuf>,
    /// `sandbox.apiApps`.
    pub sandbox_api_apps: Vec<String>,
    /// organismd's soft and hard limits on open files; unset takes the test's,
    /// which `devenv shell` raises.
    pub open_files: Option<(u64, u64)>,
    /// The data directory; unset gives each daemon a fresh one. Pin it
    /// across a restart to keep Instance and tailnet state.
    pub data_dir: Option<PathBuf>,
    /// organismd's working directory; unset takes the test's.
    pub current_dir: Option<PathBuf>,
    /// The config's `storageCredentials` section, `shared` by default,
    /// since organismd refuses a fresh install that leaves it unset;
    /// `None` leaves it out.
    pub storage_credentials: Option<Value>,
}

impl Default for DaemonConfig {
    fn default() -> Self {
        Self {
            workerd: Workerd::Pinned,
            budget_memory_mb: None,
            limits_mode: None,
            request_timeout: None,
            socket_dir_mode: 0o700,
            lease_ttl_seconds: None,
            endpoint: None,
            api_token: None,
            api_listen: None,
            secrets_identity: None,
            secrets_identity_credential: false,
            env: Vec::new(),
            roll_timeout_seconds: None,
            unready_restart_seconds: None,
            migration_timeout_seconds: None,
            router_body_limit: None,
            operator_body_limit: None,
            port_range: None,
            log_file: None,
            tailscale: None,
            public: None,
            sandbox: None,
            sandbox_read_paths: Vec::new(),
            sandbox_api_apps: Vec::new(),
            open_files: None,
            data_dir: None,
            current_dir: None,
            storage_credentials: Some(json!({ "mode": "shared" })),
        }
    }
}

const REMOTE_ANNOUNCEMENT: &str = "organismd: remote API listening on ";

pub struct Daemon {
    child: Child,
    pub socket: PathBuf,
    pub data_dir: PathBuf,
    /// The TCP API's address, when [`DaemonConfig::api_token`] asked for one.
    pub remote: Option<SocketAddr>,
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

    /// Starts `organismctl layout back` with `args` on the config organismd
    /// would get.
    pub fn way_back(&self, bucket: &TestBucket, config: &DaemonConfig, args: &[&str]) -> WayBack {
        let dir = TempDir::new().expect("create the command's temp dir");
        let mut command = self.command(bucket, config, dir.path(), &["layout", "back"]);
        let mut child = (command.args(args))
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .expect("start organismctl layout back");
        let output = Arc::new(Mutex::new(String::new()));
        let readers = [
            collect(child.stdout.take().unwrap(), output.clone(), None),
            collect(child.stderr.take().unwrap(), output.clone(), None),
        ];
        WayBack {
            child,
            output,
            readers: readers.into(),
            _dir: dir,
        }
    }

    /// The command that starts organismd on a config for `bucket` in `dir`.
    fn daemon_command(&self, bucket: &TestBucket, config: &DaemonConfig, dir: &Path) -> Command {
        self.command(bucket, config, dir, &["daemon"])
    }

    /// Writes a config for `bucket` into `dir` and returns the command that
    /// runs `subcommand` on it, with the bucket credentials in its environment.
    fn command(
        &self,
        bucket: &TestBucket,
        config: &DaemonConfig,
        dir: &Path,
        subcommand: &[&str],
    ) -> Command {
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
            api["listen"] = json!(
                config
                    .api_listen
                    .unwrap_or_else(|| "127.0.0.1:0".parse().unwrap())
            );
        }
        let mut body = json!({
            "bucket": bucket.name,
            "endpoint": config.endpoint.as_ref().unwrap_or(&self.store.endpoint),
            "region": self.store.region,
            "dataDir": config.data_dir.clone().unwrap_or_else(|| dir.join("data")),
            "api": api,
            "limits": { "mode": config.limits_mode.as_deref().unwrap_or("none") },
            "budget": { "memoryMb": config.budget_memory_mb.unwrap_or_else(Harness::memory_budget_mb) },
        });
        let credentials = dir.join("credentials");
        if let Some(identity) = &config.secrets_identity {
            body["secrets"] = json!({});
            let identity_file = credentials.join("organism-secrets-identity");
            if !config.secrets_identity_credential {
                body["secrets"]["identityFile"] = json!(identity_file);
            }
            std::fs::DirBuilder::new()
                .mode(0o700)
                .create(&credentials)
                .expect("create the credentials dir");
            std::fs::OpenOptions::new()
                .write(true)
                .create_new(true)
                .mode(0o600)
                .open(&identity_file)
                .and_then(|mut file| file.write_all(identity.as_bytes()))
                .expect("write the secrets identity file");
        }
        if let Some(timeout) = config.roll_timeout_seconds {
            body["rollTimeoutSeconds"] = json!(timeout);
        }
        if let Some(seconds) = config.unready_restart_seconds {
            body["unreadyRestartSeconds"] = json!(seconds);
        }
        if let Some(seconds) = config.migration_timeout_seconds {
            body["d1"] = json!({ "migrationTimeoutSeconds": seconds });
        }
        if let Some(bytes) = config.router_body_limit {
            body["limits"]["maxRequestBodyBytes"] = json!(bytes);
        }
        if let Some(bytes) = config.operator_body_limit {
            body["operator"]["maxBodyBytes"] = json!(bytes);
        }
        if let Some((first, last)) = config.port_range.or_else(super::daemon_port_range) {
            body["portRange"] = json!({ "first": first, "last": last });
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
        let text = format!("// Written by the integration harness.\n{body:#}\n");
        std::fs::write(&path, text).expect("write the daemon config");

        let mut command = Command::new(ORGANISMCTL);
        command
            .args(subcommand)
            .arg("--config")
            .arg(&path)
            .env("AWS_ACCESS_KEY_ID", &self.store.access_key)
            .env("AWS_SECRET_ACCESS_KEY", &self.store.secret_key)
            .env_remove("ORGANISM_API_TOKEN")
            .env_remove("ORGANISM_SECRETS_IDENTITY")
            .env_remove("ORGANISM_TAILSCALE_CLIENT_SECRET")
            .env_remove("CREDENTIALS_DIRECTORY")
            // A test that runs tailscaled says where its socket goes.
            .env_remove("XDG_RUNTIME_DIR")
            .env_remove("ORGANISM_TEST_WORKERD_VERSION")
            .stdin(Stdio::null());
        if let Some(dir) = &config.current_dir {
            command.current_dir(dir);
        }
        if let Some(token) = &config.api_token {
            command.env("ORGANISM_API_TOKEN", token);
        }
        if config.secrets_identity_credential {
            command.env("CREDENTIALS_DIRECTORY", &credentials);
        }
        command.envs(config.env.iter().map(|(key, value)| (key, value)));
        if config.workerd == Workerd::Previous {
            let devenv = |name: &str| {
                std::env::var(name)
                    .unwrap_or_else(|_| panic!("{name} is unset; run inside `devenv shell`"))
            };
            let path = (config.env.iter().rev())
                .find(|(key, _)| key == "PATH")
                .map_or_else(|| devenv("PATH"), |(_, path)| path.clone());
            let previous = devenv("ORGANISM_TEST_PREVIOUS_WORKERD");
            command.env("PATH", format!("{previous}:{path}")).env(
                "ORGANISM_TEST_WORKERD_VERSION",
                devenv("ORGANISM_TEST_PREVIOUS_WORKERD_VERSION"),
            );
        }
        if let Some((soft, hard)) = config.open_files {
            let limit = libc::rlimit {
                rlim_cur: soft,
                rlim_max: hard,
            };
            // SAFETY: the closure makes one async-signal-safe syscall.
            unsafe {
                command.pre_exec(move || match libc::setrlimit(libc::RLIMIT_NOFILE, &limit) {
                    0 => Ok(()),
                    _ => Err(std::io::Error::last_os_error()),
                });
            }
        }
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
        exchange(stream, method, path, &header_lines(headers), body)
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
        let auth = token
            .map(|token| format!("Authorization: Bearer {token}\r\n"))
            .unwrap_or_default();
        let headers = format!("{auth}{}", header_lines(headers));
        exchange(self.connect_remote(), method, path, &headers, body)
    }

    fn connect_remote(&self) -> TcpStream {
        let address = self.remote.expect("the daemon serves no TCP API");
        let stream = TcpStream::connect(address).expect("connect to organismd over TCP");
        stream.set_read_timeout(Some(self.request_timeout)).unwrap();
        stream
    }

    /// Sends one request to the TCP API but its body's last byte, and waits
    /// until organismd, past the headers, asks for the body.
    pub fn hold_remote_request(
        &self,
        method: &str,
        path: &str,
        token: &str,
        headers: &[(&str, &str)],
        body: Value,
    ) -> HeldRequest {
        let mut stream = self.connect_remote();
        let headers = header_lines(headers);
        let mut body = body.to_string().into_bytes();
        write!(
            stream,
            "{method} {path} HTTP/1.1\r\nHost: organismd\r\nConnection: close\r\nAuthorization: Bearer {token}\r\n{headers}Content-Type: application/json\r\nExpect: 100-continue\r\nContent-Length: {}\r\n\r\n",
            body.len()
        )
        .unwrap();
        // Read alone, so nothing of the answer proper is taken with it.
        const CONTINUE: &[u8] = b"HTTP/1.1 100 Continue\r\n\r\n";
        let mut asked = [0; CONTINUE.len()];
        stream.read_exact(&mut asked).expect("read the 100");
        assert_eq!(
            asked,
            CONTINUE,
            "{method} {path}: {}",
            String::from_utf8_lossy(&asked)
        );
        let last = body.pop().expect("a body to hold");
        stream.write_all(&body).unwrap();
        HeldRequest { stream, last }
    }

    /// Sends one whole request to the TCP API and answers its connection,
    /// which a test drops to disconnect before organismd has answered.
    pub fn send_remote_request(
        &self,
        method: &str,
        path: &str,
        token: &str,
        headers: &[(&str, &str)],
        body: Value,
    ) -> TcpStream {
        let mut stream = self.connect_remote();
        let headers = header_lines(headers);
        let body = body.to_string();
        write!(
            stream,
            "{method} {path} HTTP/1.1\r\nHost: organismd\r\nConnection: close\r\nAuthorization: Bearer {token}\r\n{headers}Content-Type: application/json\r\nContent-Length: {}\r\n\r\n{body}",
            body.len()
        )
        .unwrap();
        stream
    }

    /// Mints a stored API token (`POST /api-tokens`) over the Unix socket.
    pub fn mint(&self, token: Value) -> ApiToken {
        let (status, minted) = self.request("POST", "/api-tokens", Some(token.clone()));
        assert_eq!(status, 201, "mint {token}: {minted}");
        let field = |field: &str| minted[field].as_str().unwrap().to_string();
        ApiToken {
            id: field("id"),
            value: field("token"),
        }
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
                .any(|line| line.starts_with("organismd: workerd ") && line.contains(" on bucket "))
                .then_some(())
        })
    }

    /// The loopback address of the App's Instance, from the public port
    /// `GET /apps/{name}` reports: what an external ingress, or the App's
    /// Tailscale Service, proxies to.
    pub fn app_address(&self, app: &str) -> String {
        self.wait_restored();
        let (status, body) = self.request("GET", &format!("/apps/{app}"), None);
        assert_eq!(status, 200, "get App {app}: {body}");
        let port = body["port"].as_u64().expect("the App reports its port");
        format!("127.0.0.1:{port}")
    }

    /// Sends `GET path` to the App's Instance on its reported port and returns
    /// the status and body.
    pub fn app_get(&self, app: &str, path: &str) -> (u16, String) {
        http_get(&self.app_address(app), path)
    }

    /// Runs `organismctl` against this daemon's socket.
    pub fn organismctl(&self, args: &[&str]) -> Output {
        Command::new(ORGANISMCTL)
            .args(args)
            .env("ORGANISM_SOCKET", &self.socket)
            .env_remove("ORGANISM_URL")
            .env_remove("ORGANISM_API_TOKEN")
            .output()
            .expect("run organismctl")
    }

    /// Runs `organismctl` against this daemon's TCP API with `token`.
    pub fn organismctl_remote(&self, token: &str, args: &[&str]) -> Output {
        let address = self.remote.expect("the daemon serves no TCP API");
        Command::new(ORGANISMCTL)
            .args(args)
            .env_remove("ORGANISM_SOCKET")
            .env("ORGANISM_URL", format!("http://{address}"))
            .env("ORGANISM_API_TOKEN", token)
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
        // libtest shows this for a failed test alone. A refused connection, say,
        // is explained only by why the App's Instance isn't running.
        if thread::panicking() {
            eprintln!(
                "organismd logs ({}):\n{}",
                self.data_dir.display(),
                self.logs()
            );
        }
        if self.exit.is_none() && !thread::panicking() {
            self.stop();
        } else if self.exit.is_none() {
            let _ = self.child.kill();
            let _ = self.child.wait();
        }
    }
}

/// A running `organismctl layout back`.
pub struct WayBack {
    child: Child,
    output: Arc<Mutex<String>>,
    readers: Vec<thread::JoinHandle<()>>,
    _dir: TempDir,
}

impl WayBack {
    pub fn pid(&self) -> u32 {
        self.child.id()
    }

    /// What it has printed so far, on both streams.
    pub fn output(&self) -> String {
        self.output.lock().unwrap().clone()
    }

    /// Its exit code once it has ended by itself.
    pub fn ended(&mut self) -> Option<i32> {
        let status = self.child.try_wait().unwrap()?;
        Some(status.code().expect("an exit code"))
    }

    /// Waits for it to end, and returns its exit code and all it printed.
    pub fn wait(mut self, timeout: Duration) -> (i32, String) {
        let deadline = Instant::now() + timeout;
        let code = loop {
            if let Some(code) = self.ended() {
                break code;
            }
            if Instant::now() >= deadline {
                panic!("organismctl layout back did not end:\n{}", self.output());
            }
            thread::sleep(Duration::from_millis(50));
        };
        for reader in self.readers.drain(..) {
            reader.join().unwrap();
        }
        (code, self.output())
    }

    /// Kills it with SIGKILL, as a crash would, and waits for it.
    pub fn kill(mut self) {
        self.child.kill().expect("kill organismctl");
        self.child.wait().expect("wait for organismctl");
    }
}

impl Drop for WayBack {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

/// A stored API token.
pub struct ApiToken {
    pub id: String,
    /// What a request presents as its bearer token.
    pub value: String,
}

/// A request whose body's last byte is still to send.
pub struct HeldRequest {
    stream: TcpStream,
    last: u8,
}

impl HeldRequest {
    /// Sends the last byte, unless organismd answers without it, and reads
    /// the response.
    pub fn finish(mut self) -> (u16, Value) {
        let timeout = self.stream.read_timeout().unwrap();
        self.stream
            .set_read_timeout(Some(Duration::from_secs(1)))
            .unwrap();
        if self.stream.peek(&mut [0]).is_err() {
            self.stream.write_all(&[self.last]).unwrap();
        }
        self.stream.set_read_timeout(timeout).unwrap();
        self.answer()
    }

    /// Reads the response to the unfinished request.
    pub fn answer(mut self) -> (u16, Value) {
        read_response(&mut self.stream)
    }
}

/// `headers` as the lines of a request, each ending in CRLF.
fn header_lines(headers: &[(&str, &str)]) -> String {
    headers
        .iter()
        .map(|(name, value)| format!("{name}: {value}\r\n"))
        .collect()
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
    read_response(&mut stream)
}

/// Reads a whole response, to the end of its connection.
fn read_response(stream: &mut impl Read) -> (u16, Value) {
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
    let decoded;
    let body = if head
        .to_ascii_lowercase()
        .contains("transfer-encoding: chunked")
    {
        decoded = dechunk(body).expect("malformed chunked response");
        decoded.as_str()
    } else {
        body
    };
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
) -> thread::JoinHandle<()> {
    thread::spawn(move || {
        for line in BufReader::new(stream).lines().map_while(Result::ok) {
            if let Some(file) = &mirror {
                writeln!(file.lock().unwrap(), "{line}").ok();
            }
            let mut logs = logs.lock().unwrap();
            logs.push_str(&line);
            logs.push('\n');
        }
    })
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
