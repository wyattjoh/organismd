//! Process launcher for one workerd App Instance.
//!
//! The caller supplies the complete encoded Config. Config generation and
//! switching the production supervisor to workerd are deliberately separate
//! responsibilities.

#![allow(
    dead_code,
    reason = "the launcher is a public seam consumed by INFRA-445 and INFRA-446"
)]

use std::collections::VecDeque;
use std::fs::{self, OpenOptions};
use std::io::{self, Write};
use std::net::{SocketAddr, TcpListener};
use std::os::fd::AsRawFd;
use std::os::unix::fs::{
    FileTypeExt as _, MetadataExt as _, OpenOptionsExt as _, PermissionsExt as _,
};
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::process::{ExitStatus, Stdio};
use std::time::Duration;

use anyhow::{Context, bail};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpStream, UnixStream as TokioUnixStream};
use tokio::process::{Child, Command};
use tokio_util::sync::CancellationToken;

use crate::metrics::receiver::Receiver;
use crate::sandbox::landlock::Ruleset;
use crate::storage::endpoint::Access;
use crate::workerd::cgroup::InstanceCgroup;

const STOP_TIMEOUT: Duration = Duration::from_secs(10);
const CONFIG_TIMEOUT: Duration = Duration::from_secs(10);
/// How long an Instance's killed process tree has to exit and close its output.
const TREE_TIMEOUT: Duration = Duration::from_secs(2);
const TREE_POLL: Duration = Duration::from_millis(10);
/// How much of an Instance's stderr organismd keeps to explain a failure. It
/// is daemon memory, which the Instance's Ceiling doesn't bound.
const STDERR_TAIL_BYTES: usize = 64 * 1024;

/// Bound listeners owned by organismd and passed to workerd by descriptor.
pub struct InstanceSockets {
    pub public: TcpListener,
    pub operator: UnixListener,
    pub cluster: SocketAddr,
    /// The listener of each address that has its own, by socket name.
    addresses: Vec<(String, TcpListener)>,
    operator_path: PathBuf,
    _operator_dir: Option<tempfile::TempDir>,
}

impl InstanceSockets {
    /// Give the Instance an owned, short, private socket directory outside dataDir,
    /// and a listener on each of `addresses`.
    pub(crate) fn bind_private(
        public: SocketAddr,
        cluster: SocketAddr,
        addresses: Vec<(String, SocketAddr)>,
    ) -> anyhow::Result<Self> {
        let directory = tempfile::Builder::new().prefix("organism-op-").tempdir()?;
        let mut sockets = Self::bind(public, directory.path(), "operator.sock", cluster)?;
        sockets._operator_dir = Some(directory);
        for (name, address) in addresses {
            let listener = TcpListener::bind(address)
                .with_context(|| format!("bind address listener {address}"))?;
            listener.set_nonblocking(true)?;
            sockets.addresses.push((name, listener));
        }
        Ok(sockets)
    }

    /// Bind the public TCP listener, a private per-Instance Unix Operator
    /// socket, and the slot's second (cluster) TCP port.
    pub fn bind(
        public: SocketAddr,
        operator_dir: &Path,
        operator_name: &str,
        cluster: SocketAddr,
    ) -> anyhow::Result<Self> {
        if public.ip() != cluster.ip() || public.port().checked_add(1) != Some(cluster.port()) {
            bail!(
                "workerd cluster listener must use the slot's second port immediately after the public port"
            );
        }
        fs::create_dir_all(operator_dir)
            .with_context(|| format!("create Operator directory {}", operator_dir.display()))?;
        fs::set_permissions(operator_dir, fs::Permissions::from_mode(0o700))?;
        let metadata = fs::metadata(operator_dir)?;
        // SAFETY: geteuid has no preconditions.
        if metadata.uid() != unsafe { libc::geteuid() } || metadata.mode() & 0o777 != 0o700 {
            bail!("Operator directory must be owned by the daemon and have mode 0700");
        }
        let operator_path = operator_dir.join(operator_name);
        if let Ok(metadata) = fs::symlink_metadata(&operator_path) {
            if !metadata.file_type().is_socket() || metadata.uid() != unsafe { libc::geteuid() } {
                bail!("refusing to replace a non-daemon Unix Operator socket");
            }
            fs::remove_file(&operator_path)?;
        }
        let public = TcpListener::bind(public).context("bind public socket")?;
        let operator = UnixListener::bind(&operator_path).context("bind Unix Operator socket")?;
        let sockets = Self {
            public,
            operator,
            cluster,
            addresses: Vec::new(),
            operator_path,
            _operator_dir: None,
        };
        fs::set_permissions(&sockets.operator_path, fs::Permissions::from_mode(0o600))?;
        sockets.public.set_nonblocking(true)?;
        sockets.operator.set_nonblocking(true)?;
        Ok(sockets)
    }
}

impl Drop for InstanceSockets {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.operator_path);
    }
}

#[derive(Clone, Debug)]
pub struct SocketNames {
    pub public: String,
    pub operator: String,
}

/// Arguments for an Instance launch. `config` is the encoded Cap'n Proto
/// App Config and is only ever written to the child's stdin.
pub struct InstanceSpec {
    pub program: PathBuf,
    pub config: Vec<u8>,
    /// Don't surface runtime diagnostics that may repeat a native secret.
    pub confidential_config: bool,
    pub data_dir: PathBuf,
    pub bucket: String,
    pub region: String,
    pub credentials: CredentialsFile,
    /// Trust the CA certificates organismd's environment names, as the App's
    /// Outbound filter does, for the TLS workerd starts in its tunnels.
    pub ca_env: bool,
    /// Its way into organismd's storage endpoint, closed once it is reaped.
    pub storage_access: Option<Access>,
    pub sockets: InstanceSockets,
    pub socket_names: SocketNames,
    /// The per-Instance Landlock rules, or `None` only for sandbox.mode none.
    pub sandbox: Option<Ruleset>,
    /// The Instance's delegated cgroup v2 child, when `limits.mode` is cgroup.
    pub cgroup: Option<InstanceCgroup>,
    /// Where workerd posts its spans, or `None` when its Config exports none.
    /// Held until the Instance is reaped.
    pub metrics: Option<Receiver>,
}

/// A rename-rotated workerd AWS credentials file, in a directory only
/// organismd writes: these writes follow symlinks.
#[derive(Clone)]
pub struct CredentialsFile {
    path: PathBuf,
}

impl CredentialsFile {
    pub fn new(
        directory: &Path,
        access_key_id: &str,
        secret_access_key: &str,
        session_token: Option<&str>,
    ) -> anyhow::Result<Self> {
        let file = Self::named(directory, "aws-credentials")?;
        file.rotate(access_key_id, secret_access_key, session_token)?;
        Ok(file)
    }

    /// The Instance's key to organismd's own storage endpoint.
    pub fn for_endpoint(directory: &Path, key: &str) -> anyhow::Result<Self> {
        let file = Self::named(directory, "endpoint-credentials")?;
        file.rotate(key, key, None)?;
        Ok(file)
    }

    fn named(directory: &Path, name: &str) -> anyhow::Result<Self> {
        fs::create_dir_all(directory)?;
        fs::set_permissions(directory, fs::Permissions::from_mode(0o700))?;
        let metadata = fs::metadata(directory)?;
        // SAFETY: geteuid has no preconditions.
        if metadata.uid() != unsafe { libc::geteuid() } || metadata.mode() & 0o777 != 0o700 {
            bail!("workerd credential directory must be owned by the daemon and have mode 0700");
        }
        Ok(Self {
            path: directory.join(name),
        })
    }

    /// The file of a running Instance, to rotate it.
    pub fn at(path: PathBuf) -> Self {
        Self { path }
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    /// Replace by rename, as required by workerd's credential file watcher.
    pub fn rotate(
        &self,
        access_key_id: &str,
        secret_access_key: &str,
        session_token: Option<&str>,
    ) -> anyhow::Result<()> {
        let temp = self
            .path
            .with_extension(format!("next-{}", std::process::id()));
        // A temp an earlier failed rotation left would refuse create_new.
        match fs::remove_file(&temp) {
            Err(error) if error.kind() != std::io::ErrorKind::NotFound => return Err(error.into()),
            _ => {}
        }
        let written = (|| -> std::io::Result<()> {
            let mut file = OpenOptions::new()
                .write(true)
                .create_new(true)
                .mode(0o600)
                .open(&temp)?;
            writeln!(file, "AWS_ACCESS_KEY_ID={access_key_id}")?;
            writeln!(file, "AWS_SECRET_ACCESS_KEY={secret_access_key}")?;
            if let Some(token) = session_token {
                writeln!(file, "AWS_SESSION_TOKEN={token}")?;
            }
            file.sync_all()
        })();
        let renamed = written.map_err(anyhow::Error::from).and_then(|()| {
            fs::rename(&temp, &self.path).context("rotate workerd credentials by rename")
        });
        if renamed.is_err() {
            let _ = fs::remove_file(&temp);
        }
        renamed
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ListenEvent {
    pub name: String,
    pub port: u16,
}

/// A launched workerd process. Readiness requires all named listener events
/// and a successful cluster `GET /ready` while the process remains alive.
pub struct Instance {
    child: Child,
    sockets: Option<InstanceSockets>,
    control: TokioUnixStream,
    events: Vec<ListenEvent>,
    expected_sockets: [String; 2],
    /// `None` once collected.
    output: Option<Output>,
    /// The child's pid, which also names the process group it leads.
    group: libc::pid_t,
    tree_killed: bool,
    cgroup: Option<InstanceCgroup>,
    credentials: CredentialsFile,
    _metrics: Option<Receiver>,
    _storage_access: Option<Access>,
}

/// The tasks draining an Instance's stdout and stderr.
struct Output {
    stdout: tokio::task::JoinHandle<()>,
    stderr: tokio::task::JoinHandle<Vec<u8>>,
    /// Ends both tasks before the pipes do.
    cut: CancellationToken,
}

impl Output {
    fn drain(
        stdout: impl AsyncRead + Unpin + Send + 'static,
        stderr: impl AsyncRead + Unpin + Send + 'static,
        confidential: bool,
        watch: Option<ExporterWatch>,
    ) -> Self {
        let cut = CancellationToken::new();
        Self {
            stdout: tokio::spawn(discard_output(stdout, cut.clone())),
            stderr: tokio::spawn({
                let cut = cut.clone();
                // Nothing of a confidential Config's diagnostics is kept.
                let keep = if confidential { 0 } else { STDERR_TAIL_BYTES };
                async move { drain_to_tail(stderr, cut, keep, watch).await }
            }),
            cut,
        }
    }

    /// The stderr tail, once both pipes close. A process that outlived the
    /// Instance can hold them open, so at `deadline` it is what came by then.
    async fn collect(self, deadline: tokio::time::Instant) -> Vec<u8> {
        let Self {
            stdout,
            stderr,
            cut,
        } = self;
        let drained = async { tokio::join!(stdout, stderr).1.unwrap_or_default() };
        tokio::pin!(drained);
        tokio::select! {
            tail = &mut drained => tail,
            _ = tokio::time::sleep_until(deadline) => {
                eprintln!("organismd: a process outside the stopped workerd Instance still holds its output open");
                cut.cancel();
                drained.await
            }
        }
    }
}

impl Instance {
    pub async fn launch(spec: InstanceSpec) -> anyhow::Result<Self> {
        Self::launch_with_fence(spec, &CancellationToken::new()).await
    }

    /// Start the child and deliver its Config; fence loss while the pipe is
    /// blocked kills and reaps it before returning.
    pub(crate) async fn launch_with_fence(
        spec: InstanceSpec,
        fence: &CancellationToken,
    ) -> anyhow::Result<Self> {
        Self::launch_until(spec, fence, &CancellationToken::new()).await
    }

    /// Shutdown also discards an unpublished child rather than draining it.
    pub(crate) async fn launch_until(
        spec: InstanceSpec,
        fence: &CancellationToken,
        closing: &CancellationToken,
    ) -> anyhow::Result<Self> {
        if !spec.bucket.starts_with("s3://") || spec.bucket.ends_with('/') {
            bail!("workerd cluster bucket must be s3://<bucket>/<app> without a trailing slash");
        }
        fs::create_dir_all(&spec.data_dir).with_context(|| {
            format!("create Instance data directory {}", spec.data_dir.display())
        })?;
        let data_dir = spec.data_dir.canonicalize()?;
        let operator_dir = spec
            .sockets
            .operator_path
            .parent()
            .context("Operator socket has no directory")?
            .canonicalize()?;
        if data_dir.starts_with(&operator_dir) || operator_dir.starts_with(&data_dir) {
            bail!("Operator socket directory must be outside the Instance data directory");
        }
        if spec
            .credentials
            .path()
            .canonicalize()?
            .starts_with(&data_dir)
        {
            bail!("workerd credentials file must be outside the Instance data directory");
        }
        fs::create_dir_all(data_dir.join("tmp"))?;
        let (control, child_control) = control_stream_pair()?;
        let control_fd = child_control.as_raw_fd();
        let cgroup_fd = spec.cgroup.as_ref().map(InstanceCgroup::process_fd);
        let public_fd = spec.sockets.public.as_raw_fd();
        let operator_fd = spec.sockets.operator.as_raw_fd();
        let addresses = &spec.sockets.addresses;
        let inherited: Vec<_> = [public_fd, operator_fd, control_fd]
            .into_iter()
            .chain(addresses.iter().map(|(_, listener)| listener.as_raw_fd()))
            .collect();
        let mut command = Command::new(&spec.program);
        command
            .env_clear()
            .args(["serve", "--binary", "-", "--experimental"])
            // ADR 0034. Releases that read layout 1, which only tests run, have
            // one thread and refuse the flag.
            .args((crate::workerd::layout() > 1).then_some("--multithreaded=off"))
            .args([
                "--socket-fd",
                &format!("{}={public_fd}", spec.socket_names.public),
            ])
            .args([
                "--socket-fd",
                &format!("{}={operator_fd}", spec.socket_names.operator),
            ])
            .args(addresses.iter().flat_map(|(name, listener)| {
                let socket = format!("{name}={}", listener.as_raw_fd());
                ["--socket-fd".to_owned(), socket]
            }))
            .args(["--cluster-addr", &spec.sockets.cluster.to_string()])
            .args(["--control-fd", &control_fd.to_string()])
            .env("AWS_REGION", &spec.region)
            .env("AWS_CREDENTIALS_FILE", spec.credentials.path())
            .env("HOME", &data_dir)
            .env("TMPDIR", data_dir.join("tmp"))
            .envs(
                spec.ca_env
                    .then(crate::process::ca_env)
                    .into_iter()
                    .flatten(),
            )
            .current_dir(&data_dir)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true);
        // Workerd requires descriptors inherited without CLOEXEC. Tokio's
        // pipes remain CLOEXEC; these listeners and the control socket
        // are explicitly made inheritable immediately before exec.
        unsafe {
            use std::os::unix::process::CommandExt;
            command.as_std_mut().pre_exec(move || {
                for &fd in &inherited {
                    let flags = libc::fcntl(fd, libc::F_GETFD);
                    if flags < 0 || libc::fcntl(fd, libc::F_SETFD, flags & !libc::FD_CLOEXEC) < 0 {
                        return Err(io::Error::last_os_error());
                    }
                }
                if let Some(fd) = cgroup_fd {
                    InstanceCgroup::attach_current_process(fd)?;
                }
                Ok(())
            });
        }
        crate::process::supervise(&mut command, spec.sandbox);
        if fence.is_cancelled() {
            bail!("organismd no longer holds the Bucket lease");
        }
        if closing.is_cancelled() {
            bail!("organismd is stopping");
        }
        let mut child = command.spawn().context("start workerd")?;
        drop(child_control);
        let mut stdin = child.stdin.take().context("workerd stdin was not piped")?;
        let stderr = child
            .stderr
            .take()
            .context("workerd stderr was not piped")?;
        let stdout = child
            .stdout
            .take()
            .context("workerd stdout was not piped")?;
        let group = child.id().context("workerd has no pid")? as libc::pid_t;
        let mut instance = Self {
            child,
            sockets: Some(spec.sockets),
            control,
            events: Vec::new(),
            expected_sockets: [spec.socket_names.public, spec.socket_names.operator],
            output: Some(Output::drain(
                stdout,
                stderr,
                spec.confidential_config,
                spec.metrics
                    .as_ref()
                    .map(|metrics| ExporterWatch::new(metrics.exporter_dropped())),
            )),
            group,
            tree_killed: false,
            cgroup: spec.cgroup,
            credentials: spec.credentials.clone(),
            _metrics: spec.metrics,
            _storage_access: spec.storage_access,
        };
        let written = tokio::select! {
            biased;
            _ = fence.cancelled() => Err(anyhow::anyhow!("organismd no longer holds the Bucket lease")),
            _ = closing.cancelled() => Err(anyhow::anyhow!("organismd is stopping")),
            written = tokio::time::timeout(CONFIG_TIMEOUT, async {
                stdin.write_all(&spec.config).await?;
                stdin.shutdown().await
            }) => written.context("timed out writing encoded Config to workerd stdin")
                .and_then(|result| result.context("write encoded Config to workerd stdin")),
        };
        drop(stdin);
        match written {
            Ok(()) => Ok(instance),
            Err(error) => Err(instance.discard(error).await),
        }
    }

    /// Whether the Instance has a socket for its spans.
    pub fn recorded(&self) -> bool {
        self._metrics.is_some()
    }

    /// The socket its spans go to.
    #[cfg(test)]
    pub(crate) fn metrics_socket(&self) -> Option<&Path> {
        self._metrics.as_ref().map(Receiver::socket)
    }

    pub async fn wait_ready(&mut self, timeout: Duration) -> anyhow::Result<()> {
        let deadline = tokio::time::Instant::now()
            .checked_add(timeout)
            .context("workerd readiness deadline is too large")?;
        let addresses: Vec<String> = (self.sockets.iter())
            .flat_map(|sockets| &sockets.addresses)
            .map(|(name, _)| name.clone())
            .collect();
        while !(self.expected_sockets.iter())
            .chain(&addresses)
            .all(|name| self.events.iter().any(|event| &event.name == name))
        {
            if let Some(status) = self.child.try_wait()? {
                return Err(self.failure(status).await);
            }
            let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
            if remaining.is_zero() {
                bail!("timed out waiting for workerd listen events");
            }
            // The control stream alone doesn't tell of an exit: a process
            // workerd forked can hold its other end open.
            let line = tokio::select! {
                biased;
                line = tokio::time::timeout(remaining, read_line(&mut self.control)) => {
                    line.context("timed out reading workerd control events")??
                }
                status = self.child.wait() => {
                    let status = status.context("reap workerd")?;
                    return Err(self.failure(status).await);
                }
            };
            let event: serde_json::Value =
                serde_json::from_str(&line).context("parse workerd control event")?;
            if event["event"].as_str() == Some("listen") {
                self.events.push(ListenEvent {
                    name: event["socket"].as_str().unwrap_or_default().to_string(),
                    port: event["port"].as_u64().unwrap_or_default() as u16,
                });
            }
        }
        let sockets = self.sockets.as_ref().unwrap();
        let cluster = sockets.cluster;
        loop {
            if let Some(status) = self.child.try_wait()? {
                return Err(self.failure(status).await);
            }
            let probe_deadline = deadline.min(tokio::time::Instant::now() + Duration::from_secs(1));
            if let Ok(Ok(true)) = tokio::time::timeout_at(probe_deadline, ready(cluster)).await {
                if let Some(status) = self.child.try_wait()? {
                    return Err(self.failure(status).await);
                }
                return Ok(());
            }
            if tokio::time::Instant::now() >= deadline {
                bail!("workerd did not become ready on cluster listener");
            }
            tokio::time::sleep_until(
                deadline.min(tokio::time::Instant::now() + Duration::from_millis(50)),
            )
            .await;
        }
    }

    /// The file with the App's storage credentials, which the R2 proxy rereads
    /// when it is replaced by rename.
    pub(crate) fn credentials(&self) -> &CredentialsFile {
        &self.credentials
    }

    /// The cluster listener the Instance answers `GET /ready` on.
    pub(crate) fn cluster_addr(&self) -> SocketAddr {
        self.sockets
            .as_ref()
            .expect("live Instance sockets")
            .cluster
    }

    pub fn listen_events(&self) -> &[ListenEvent] {
        &self.events
    }

    /// The owned workerd process ID while it is running.
    pub(crate) fn operator_path(&self) -> &Path {
        &self
            .sockets
            .as_ref()
            .expect("live Instance sockets")
            .operator_path
    }

    pub fn pid(&self) -> Option<u32> {
        self.child.id()
    }

    /// Immediately kills and reaps a candidate that must not be published.
    /// Unlike `stop`, this does not allow a graceful cluster handoff.
    pub async fn kill(mut self) -> anyhow::Result<ExitStatus> {
        self.kill_for_supervision().await
    }

    pub(crate) async fn kill_for_supervision(&mut self) -> anyhow::Result<ExitStatus> {
        self.kill_and_reap().await.map(|(status, _)| status)
    }

    /// Whether workerd is known to be gone, whatever its exit status, so it
    /// writes nothing more.
    pub(crate) fn reaped(&mut self) -> bool {
        matches!(self.child.try_wait(), Ok(Some(_)))
    }

    async fn kill_and_reap(&mut self) -> anyhow::Result<(ExitStatus, Vec<u8>)> {
        self.kill_tree();
        if self.child.try_wait()?.is_none() {
            self.child.start_kill().context("kill workerd")?;
        }
        let status = self.child.wait().await.context("reap killed workerd")?;
        Ok((status, self.finish_tree().await))
    }

    /// SIGKILLs everything the Instance started: its cgroup when it has one,
    /// else its process group, which a process can leave. Signals only once,
    /// since the group's id can be reused after the group is gone.
    fn kill_tree(&mut self) {
        if std::mem::replace(&mut self.tree_killed, true) {
            return;
        }
        if let Some(cgroup) = &self.cgroup {
            match cgroup.kill() {
                Ok(()) => return,
                Err(error) => eprintln!(
                    "organismd: could not kill workerd Instance's cgroup, killing its process group: {error:#}"
                ),
            }
        }
        // SAFETY: killpg has no memory-safety preconditions. An empty group
        // is refused with ESRCH.
        unsafe { libc::killpg(self.group, libc::SIGKILL) };
    }

    fn tree_alive(&self) -> bool {
        if let Some(cgroup) = &self.cgroup {
            return cgroup.populated().unwrap_or(false);
        }
        // SAFETY: signal zero only checks whether the group has a member.
        unsafe { libc::killpg(self.group, 0) == 0 }
    }

    /// After workerd is reaped: kills what it left running and answers its
    /// stderr tail. Both waits share one deadline.
    async fn finish_tree(&mut self) -> Vec<u8> {
        self.kill_tree();
        let deadline = tokio::time::Instant::now() + TREE_TIMEOUT;
        while self.tree_alive() {
            if tokio::time::Instant::now() >= deadline {
                eprintln!(
                    "organismd: processes a workerd Instance started are still exiting after SIGKILL"
                );
                break;
            }
            tokio::time::sleep(TREE_POLL).await;
        }
        match self.output.take() {
            Some(output) => output.collect(deadline).await,
            None => Vec::new(),
        }
    }

    /// Abort an unready Instance while preserving its startup diagnostics. The
    /// error holds an [`Unreaped`] when the process may still run.
    pub(crate) async fn discard(&mut self, error: anyhow::Error) -> anyhow::Error {
        let result = self.kill_and_reap().await;
        let error = match self.reaped() {
            true => error,
            false => error.context(Unreaped),
        };
        if self.exit_reason() == Some("oom") {
            eprintln!("organismd: workerd candidate exited (reason: oom)");
            return error.context("workerd candidate exited (reason: oom)");
        }
        match result {
            Ok((status, stderr)) if !stderr.is_empty() => error.context(format!(
                "workerd candidate exited with {status}: {}",
                String::from_utf8_lossy(&stderr).trim(),
            )),
            Ok(_) => error,
            Err(cleanup) => {
                error.context(format!("could not discard workerd candidate: {cleanup:#}"))
            }
        }
    }

    pub(crate) fn cgroup(&self) -> Option<&InstanceCgroup> {
        self.cgroup.as_ref()
    }

    /// Inspect the kernel OOM counter after reaping, before removing the cgroup.
    pub(crate) fn exit_reason(&self) -> Option<&'static str> {
        match self.cgroup.as_ref()?.oom_killed() {
            Ok(true) => Some("oom"),
            Ok(false) => None,
            Err(error) => {
                eprintln!("organismd: could not read workerd Instance's OOM counter: {error:#}");
                None
            }
        }
    }

    async fn failure(&mut self, status: ExitStatus) -> anyhow::Error {
        exited(status, &self.finish_tree().await)
    }

    /// Waits for workerd to exit on its own. The caller then calls
    /// [`Instance::clean_up`].
    pub(crate) async fn wait(&mut self) -> anyhow::Result<ExitStatus> {
        self.child.wait().await.context("reap workerd")
    }

    /// Kills whatever an Instance that exited on its own left running.
    pub(crate) async fn clean_up(&mut self) {
        self.finish_tree().await;
    }

    pub async fn stop(mut self) -> anyhow::Result<ExitStatus> {
        self.stop_fenced(&CancellationToken::new()).await
    }

    /// SIGTERM allows workerd's cluster handoff. Kill and reap immediately
    /// on a Bucket fence, or if workerd does not exit before the deadline.
    /// Whatever workerd started is killed once it has exited.
    pub(crate) async fn stop_fenced(
        &mut self,
        fence: &CancellationToken,
    ) -> anyhow::Result<ExitStatus> {
        if fence.is_cancelled() {
            return self.kill_for_supervision().await;
        }
        let Some(pid) = self.child.id() else {
            return Err(self
                .discard(anyhow::anyhow!("workerd exited before stop"))
                .await);
        };
        let pid = pid as i32;
        // SAFETY: pid is the live child process id.
        if unsafe { libc::kill(pid, libc::SIGTERM) } != 0 {
            let error = io::Error::last_os_error();
            return Err(self.discard(error.into()).await);
        }
        let (status, stderr) = tokio::select! {
            biased;
            _ = fence.cancelled() => return self.kill_for_supervision().await,
            status = tokio::time::timeout(STOP_TIMEOUT, self.child.wait()) => match status {
                Ok(status) => (status?, self.finish_tree().await),
                Err(_) => self
                    .kill_and_reap()
                    .await
                    .context("kill workerd after drain deadline")?,
            }
        };
        if !status.success() {
            return Err(exited(status, &stderr));
        }
        Ok(status)
    }
}

impl Drop for Instance {
    /// A launch that is abandoned part-way still leaves nothing running.
    fn drop(&mut self) {
        self.kill_tree();
        if let Some(output) = &self.output {
            output.cut.cancel();
        }
    }
}

/// Says in an error that an Instance's process isn't known to be gone.
#[derive(Debug)]
pub(crate) struct Unreaped;

impl std::fmt::Display for Unreaped {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("workerd may still run")
    }
}

fn exited(status: ExitStatus, stderr: &[u8]) -> anyhow::Error {
    anyhow::anyhow!(
        "workerd exited with {status}: {}",
        String::from_utf8_lossy(stderr).trim()
    )
}

/// Reads `output` to its end, or until `cut`, so its writer never blocks.
async fn discard_output(mut output: impl AsyncRead + Unpin, cut: CancellationToken) {
    let mut sink = tokio::io::sink();
    tokio::select! {
        biased;
        _ = cut.cancelled() => {}
        _ = tokio::io::copy(&mut output, &mut sink) => {}
    }
}

/// What workerd warns when its span export queue overflows.
const EXPORT_QUEUE_FULL: &[u8] = b"OTLP export queue is full; dropping spans";
/// The least time between two reports of it, however often it is printed.
const EXPORT_QUEUE_FULL_INTERVAL: Duration = Duration::from_secs(60);

/// Looks for [`EXPORT_QUEUE_FULL`] in the chunks of a stream, keeping no more
/// than one chunk and what a split warning needs.
struct ExporterWatch {
    report: Box<dyn Fn() + Send>,
    seen: Vec<u8>,
    reported: Option<tokio::time::Instant>,
}

impl ExporterWatch {
    fn new(report: impl Fn() + Send + 'static) -> Self {
        Self {
            report: Box::new(report),
            seen: Vec::new(),
            reported: None,
        }
    }

    fn read(&mut self, chunk: &[u8]) {
        if self
            .reported
            .is_some_and(|at| at.elapsed() < EXPORT_QUEUE_FULL_INTERVAL)
        {
            return;
        }
        self.seen.extend_from_slice(chunk);
        let warned = self
            .seen
            .windows(EXPORT_QUEUE_FULL.len())
            .any(|window| window == EXPORT_QUEUE_FULL);
        if warned {
            (self.report)();
            self.reported = Some(tokio::time::Instant::now());
            self.seen.clear();
        } else {
            let start = self.seen.len().saturating_sub(EXPORT_QUEUE_FULL.len() - 1);
            self.seen.drain(..start);
        }
    }
}

/// Like [`discard_output`], but returns the last `keep` bytes read and shows
/// each chunk to `watch`.
async fn drain_to_tail(
    mut output: impl AsyncRead + Unpin,
    cut: CancellationToken,
    keep: usize,
    mut watch: Option<ExporterWatch>,
) -> Vec<u8> {
    let mut tail = VecDeque::new();
    let mut chunk = [0; 8 * 1024];
    loop {
        let read = tokio::select! {
            biased;
            _ = cut.cancelled() => break,
            read = output.read(&mut chunk) => read,
        };
        let Ok(read @ 1..) = read else { break };
        if let Some(watch) = &mut watch {
            watch.read(&chunk[..read]);
        }
        tail.extend(&chunk[..read]);
        tail.drain(..tail.len().saturating_sub(keep));
    }
    tail.into()
}

fn control_stream_pair() -> anyhow::Result<(TokioUnixStream, UnixStream)> {
    let (parent, child) = UnixStream::pair()?;
    parent.set_nonblocking(true)?;
    Ok((TokioUnixStream::from_std(parent)?, child))
}

async fn read_line(stream: &mut TokioUnixStream) -> anyhow::Result<String> {
    let mut bytes = Vec::new();
    loop {
        let mut byte = [0];
        stream.read_exact(&mut byte).await?;
        if byte[0] == b'\n' {
            break;
        }
        bytes.push(byte[0]);
    }
    Ok(String::from_utf8(bytes)?)
}

pub(crate) async fn ready(addr: SocketAddr) -> anyhow::Result<bool> {
    let mut stream = TcpStream::connect(addr).await?;
    stream
        .write_all(b"GET /ready HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n")
        .await?;
    let mut response = [0; 128];
    let n = stream.read(&mut response).await?;
    Ok(response[..n].starts_with(b"HTTP/1.1 200") || response[..n].starts_with(b"HTTP/1.0 200"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(target_os = "linux")]
    mod copier;

    #[test]
    fn a_rotation_replaces_a_stale_temp_file_instead_of_failing() {
        let dir = tempfile::TempDir::new().unwrap();
        let path = dir.path().join("aws-credentials");
        let file = CredentialsFile::at(path.clone());
        let stale = path.with_extension(format!("next-{}", std::process::id()));
        fs::write(&stale, "left by a failed rotation").unwrap();
        file.rotate("id", "secret", None).unwrap();
        let content = fs::read_to_string(&path).unwrap();
        assert!(content.contains("AWS_ACCESS_KEY_ID=id"), "{content}");
        assert!(!stale.exists());
    }

    #[tokio::test]
    async fn stderr_past_the_cap_is_drained_and_only_its_tail_is_kept() {
        // A pipe far smaller than the output: the writer finishes only if it
        // is drained all the way.
        let (mut writer, reader) = tokio::io::duplex(1024);
        let mut output = vec![b'x'; 4 * STDERR_TAIL_BYTES];
        output.extend_from_slice(b"last words");
        let write = async {
            writer.write_all(&output).await.unwrap();
            drop(writer);
        };
        let (tail, ()) = tokio::time::timeout(Duration::from_secs(10), async {
            tokio::join!(
                drain_to_tail(reader, CancellationToken::new(), STDERR_TAIL_BYTES, None),
                write
            )
        })
        .await
        .expect("the writer must not block");
        assert_eq!(tail, output[output.len() - STDERR_TAIL_BYTES..]);
    }

    #[tokio::test]
    async fn a_full_export_queue_is_reported_across_chunks_and_not_too_often() {
        use std::sync::Arc;
        use std::sync::atomic::{AtomicUsize, Ordering};

        let reports = Arc::new(AtomicUsize::new(0));
        let mut watch = ExporterWatch::new({
            let reports = reports.clone();
            move || _ = reports.fetch_add(1, Ordering::Relaxed)
        });
        let count = || reports.load(Ordering::Relaxed);
        for byte in b"warning: OTLP export queue is full" {
            watch.read(&[*byte]);
        }
        watch.read(&vec![b'x'; 8192]);
        assert_eq!(count(), 0);
        assert!(watch.seen.len() < EXPORT_QUEUE_FULL.len());
        for byte in b"w: OTLP export queue is full; dropping spans; spanCount = 1\n" {
            watch.read(&[*byte]);
        }
        assert_eq!(count(), 1);
        watch.read(EXPORT_QUEUE_FULL);
        assert_eq!(count(), 1);
        watch.reported = tokio::time::Instant::now().checked_sub(EXPORT_QUEUE_FULL_INTERVAL);
        watch.read(EXPORT_QUEUE_FULL);
        assert_eq!(count(), 2);
    }

    #[tokio::test]
    async fn control_stream_pair_is_nonblocking_and_ready_for_tokio() {
        let (control, _child) = control_stream_pair().unwrap();
        assert!(control.peer_addr().is_ok());
    }

    #[tokio::test]
    async fn kill_reaps_a_candidate_without_graceful_shutdown() {
        let mut child = Command::new("sleep")
            .arg("30")
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true)
            .spawn()
            .unwrap();
        let pid = child.id().unwrap();
        let stdout = child.stdout.take().unwrap();
        let stderr = child.stderr.take().unwrap();
        let (control, _peer) = control_stream_pair().unwrap();
        let candidate = Instance {
            child,
            sockets: None,
            control,
            events: Vec::new(),
            expected_sockets: [String::new(), String::new()],
            output: Some(Output::drain(stdout, stderr, false, None)),
            group: pid as libc::pid_t,
            tree_killed: false,
            cgroup: None,
            _metrics: None,
            credentials: CredentialsFile::at(PathBuf::new()),
            _storage_access: None,
        };

        assert_eq!(candidate.pid(), Some(pid));
        let status = candidate.kill().await.unwrap();
        assert!(!status.success(), "SIGKILL must not look like a clean stop");
    }

    #[tokio::test]
    async fn a_fenced_config_write_kills_and_reaps_the_child() {
        interrupted_config_write_reaps_the_child(true).await;
    }

    #[tokio::test]
    async fn shutdown_during_config_write_kills_and_reaps_the_child() {
        interrupted_config_write_reaps_the_child(false).await;
    }

    async fn interrupted_config_write_reaps_the_child(fenced: bool) {
        let dir = tempfile::tempdir().unwrap();
        let data_dir = dir.path().join("data");
        let credentials =
            CredentialsFile::new(&dir.path().join("credentials"), "id", "secret", None).unwrap();
        let program = dir.path().join("hold-stdin");
        fs::write(
            &program,
            "#!/bin/sh\necho $$ > startup-pid\nkill -STOP $$\n",
        )
        .unwrap();
        fs::set_permissions(&program, fs::Permissions::from_mode(0o700)).unwrap();
        let socket_dir = dir.path().join("op");
        let sockets = (30_000..32_000)
            .find_map(|port| {
                let public = SocketAddr::from(([127, 0, 0, 1], port));
                let cluster = SocketAddr::from(([127, 0, 0, 1], port + 1));
                let _free_cluster = TcpListener::bind(cluster).ok()?;
                InstanceSockets::bind(public, &socket_dir, "op.sock", cluster).ok()
            })
            .unwrap();
        let public = sockets.public.local_addr().unwrap();
        let fence = CancellationToken::new();
        let closing = CancellationToken::new();
        let pid_file = data_dir.join("startup-pid");
        let launch = Instance::launch_until(
            InstanceSpec {
                program,
                config: vec![0; 4 * 1024 * 1024],
                confidential_config: false,
                data_dir,
                bucket: "s3://test/shop".into(),
                region: "us-east-1".into(),
                credentials,
                ca_env: false,
                storage_access: None,
                sockets,
                socket_names: SocketNames {
                    public: "public".into(),
                    operator: "operator".into(),
                },
                sandbox: None,
                cgroup: None,
                metrics: None,
            },
            &fence,
            &closing,
        );
        let cancel = async {
            loop {
                if let Ok(contents) = fs::read_to_string(&pid_file)
                    && let Ok(pid) = contents.trim().parse::<libc::pid_t>()
                {
                    if fenced {
                        fence.cancel();
                    } else {
                        closing.cancel();
                    }
                    break pid;
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        };
        let (result, pid) = tokio::time::timeout(Duration::from_secs(3), async {
            tokio::join!(launch, cancel)
        })
        .await
        .expect("cancellation must not wait for the Config write deadline");
        let reason = if fenced {
            "Bucket lease"
        } else {
            "organismd is stopping"
        };
        assert!(result.err().unwrap().to_string().contains(reason));
        // SAFETY: signal zero only checks whether the just-reaped PID exists.
        assert_eq!(unsafe { libc::kill(pid, 0) }, -1);
        assert_eq!(io::Error::last_os_error().raw_os_error(), Some(libc::ESRCH));
        assert!(!socket_dir.join("op.sock").exists());
        // Parallel Landlock tests fork without exec, so their short-lived
        // children can still hold a copy of the public listener.
        let deadline = tokio::time::Instant::now() + Duration::from_secs(1);
        loop {
            match TcpListener::bind(public) {
                Ok(_) => break,
                Err(error)
                    if error.kind() == io::ErrorKind::AddrInUse
                        && tokio::time::Instant::now() < deadline =>
                {
                    tokio::time::sleep(Duration::from_millis(10)).await;
                }
                Err(error) => panic!("public listener {public} was not released: {error}"),
            }
        }
    }

    #[test]
    fn credentials_are_private_and_rotation_replaces_by_rename() {
        let dir = tempfile::tempdir().unwrap();
        let credentials =
            CredentialsFile::new(dir.path(), "old-id", "old-secret", Some("old-token")).unwrap();
        let path = credentials.path().to_path_buf();
        let before = fs::metadata(&path).unwrap();
        assert_eq!(before.mode() & 0o777, 0o600);
        assert_eq!(
            fs::read_to_string(&path).unwrap(),
            "AWS_ACCESS_KEY_ID=old-id\nAWS_SECRET_ACCESS_KEY=old-secret\nAWS_SESSION_TOKEN=old-token\n"
        );
        credentials.rotate("new-id", "new-secret", None).unwrap();
        assert_eq!(
            fs::read_to_string(&path).unwrap(),
            "AWS_ACCESS_KEY_ID=new-id\nAWS_SECRET_ACCESS_KEY=new-secret\n"
        );
        assert_eq!(fs::metadata(&path).unwrap().mode() & 0o777, 0o600);
    }

    #[cfg(target_os = "linux")]
    struct FixtureBucket {
        name: String,
        endpoint: String,
        region: String,
        access_key: String,
        secret_key: String,
        weed: String,
        master: String,
    }

    #[cfg(target_os = "linux")]
    struct FixtureBucketCleanup {
        name: String,
        endpoint: String,
        region: String,
        access_key: String,
        secret_key: String,
        weed: String,
        master: String,
    }

    #[cfg(target_os = "linux")]
    impl FixtureBucket {
        fn cleanup_data(&self) -> FixtureBucketCleanup {
            FixtureBucketCleanup {
                name: self.name.clone(),
                endpoint: self.endpoint.clone(),
                region: self.region.clone(),
                access_key: self.access_key.clone(),
                secret_key: self.secret_key.clone(),
                weed: self.weed.clone(),
                master: self.master.clone(),
            }
        }

        fn shell(&self, command: &str) -> anyhow::Result<String> {
            self.cleanup_data().shell(command)
        }
    }

    #[cfg(target_os = "linux")]
    impl FixtureBucketCleanup {
        fn shell(&self, command: &str) -> anyhow::Result<String> {
            use std::io::Write as _;
            use std::process::Stdio;

            let child = std::process::Command::new("timeout")
                .args([
                    "-k",
                    "5s",
                    "20s",
                    &self.weed,
                    "shell",
                    &format!("-master={}", self.master),
                ])
                .stdin(Stdio::piped())
                .stdout(Stdio::piped())
                .stderr(Stdio::piped())
                .spawn()
                .context("run weed shell for the fixture bucket");
            let mut child = child?;
            child
                .stdin
                .take()
                .context("weed shell stdin was not piped")?
                .write_all(format!("{command}\n").as_bytes())
                .context("write weed shell command")?;
            let output = child.wait_with_output().context("wait for weed shell")?;
            if !output.status.success() {
                bail!(
                    "weed shell {command} failed ({}): {}",
                    output.status,
                    String::from_utf8_lossy(&output.stderr).trim()
                );
            }
            Ok(String::from_utf8_lossy(&output.stdout).into_owned())
        }

        async fn delete(&self) -> anyhow::Result<()> {
            use futures::TryStreamExt as _;
            use object_store::aws::AmazonS3Builder;
            use object_store::{ObjectStore as _, ObjectStoreExt as _};

            let store = AmazonS3Builder::new()
                .with_bucket_name(&self.name)
                .with_endpoint(&self.endpoint)
                .with_region(&self.region)
                .with_access_key_id(&self.access_key)
                .with_secret_access_key(&self.secret_key)
                .with_allow_http(true)
                .build()?;
            let objects = tokio::time::timeout(
                Duration::from_secs(10),
                store.list(None).try_collect::<Vec<_>>(),
            )
            .await
            .map_err(|_| anyhow::anyhow!("timed out listing fixture bucket objects"))??;
            for object in objects {
                tokio::time::timeout(Duration::from_secs(10), store.delete(&object.location))
                    .await
                    .map_err(|_| {
                        anyhow::anyhow!(
                            "timed out deleting fixture bucket object {}",
                            object.location
                        )
                    })??;
            }
            self.shell(&format!("s3.bucket.delete -name {}", self.name))?;
            Ok(())
        }
    }

    #[cfg(target_os = "linux")]
    impl Drop for FixtureBucket {
        fn drop(&mut self) {
            let bucket = self.cleanup_data();
            let (send, receive) = std::sync::mpsc::sync_channel(1);
            let _worker = std::thread::spawn(move || {
                let result = tokio::runtime::Builder::new_current_thread()
                    .enable_all()
                    .build()
                    .map_err(anyhow::Error::from)
                    .and_then(|runtime| {
                        runtime.block_on(async {
                            tokio::time::timeout(Duration::from_secs(30), bucket.delete())
                                .await
                                .map_err(|_| anyhow::anyhow!("timed out cleaning fixture bucket"))?
                        })
                    });
                let _ = send.send(result);
            });
            let cleanup = receive.recv_timeout(Duration::from_secs(35));
            let error = match cleanup {
                Ok(Ok(())) => None,
                Ok(Err(error)) => Some(error.to_string()),
                Err(error) => Some(format!("fixture bucket cleanup did not finish: {error}")),
            };
            if let Some(error) = error {
                if std::thread::panicking() {
                    eprintln!("fixture bucket cleanup failed: {error}");
                } else {
                    panic!("fixture bucket cleanup failed: {error}");
                }
            }
        }
    }

    #[cfg(target_os = "linux")]
    fn fixture_bucket() -> FixtureBucket {
        let access_key = std::env::var("ORGANISM_TEST_S3_ACCESS_KEY_ID")
            .expect("ORGANISM_TEST_S3_ACCESS_KEY_ID in the devenv test shell");
        let secret_key = std::env::var("ORGANISM_TEST_S3_SECRET_ACCESS_KEY")
            .expect("ORGANISM_TEST_S3_SECRET_ACCESS_KEY in the devenv test shell");
        let endpoint = std::env::var("ORGANISM_TEST_S3_ENDPOINT")
            .expect("ORGANISM_TEST_S3_ENDPOINT in the devenv test shell");
        let region = std::env::var("ORGANISM_TEST_S3_REGION")
            .expect("ORGANISM_TEST_S3_REGION in the devenv test shell");
        let master = std::env::var("ORGANISM_TEST_STORE_MASTER")
            .expect("ORGANISM_TEST_STORE_MASTER in the devenv test shell");
        let fixture_bucket = FixtureBucket {
            name: format!(
                "organism-workerd-{}-{}",
                std::process::id(),
                crate::lease::now_ms()
            ),
            endpoint,
            region,
            access_key,
            secret_key,
            weed: std::env::var("ORGANISM_TEST_WEED").unwrap_or_else(|_| "weed".into()),
            master,
        };
        fixture_bucket
            .shell(&format!("s3.bucket.create -name {}", fixture_bucket.name))
            .unwrap();
        fixture_bucket
    }

    /// Adjacent free ports, for an Instance's public and cluster listeners.
    #[cfg(target_os = "linux")]
    fn fixture_ports() -> (SocketAddr, SocketAddr) {
        let (first_port, last_port) = std::env::var("ORGANISM_TEST_PORT_RANGE")
            .map(|range| {
                let (first, last) = range
                    .split_once('-')
                    .expect("ORGANISM_TEST_PORT_RANGE must be <first>-<last>");
                (
                    first.parse::<u16>().expect("port range start is a u16"),
                    last.parse::<u16>().expect("port range end is a u16"),
                )
            })
            .unwrap_or((30_000, 32_767));
        assert!(
            first_port < last_port,
            "fixture port range needs at least two ports"
        );
        (first_port..last_port)
            .find_map(|port| {
                let public_addr = SocketAddr::from(([127, 0, 0, 1], port));
                let cluster_addr = SocketAddr::from(([127, 0, 0, 1], port + 1));
                let public = std::net::TcpListener::bind(public_addr).ok()?;
                let cluster = std::net::TcpListener::bind(cluster_addr).ok()?;
                drop((public, cluster));
                Some((public_addr, cluster_addr))
            })
            .expect("no adjacent public/cluster ports are free in the fixture port range")
    }

    #[cfg(target_os = "linux")]
    fn app_config_fixture(
        bucket: &str,
        app: &str,
        endpoint: &str,
        region: &str,
        credentials: &CredentialsFile,
        storage_root: &Path,
        transfer_from: Option<&crate::app_config::ClassKeys>,
    ) -> crate::workerd::config::EncodedConfig {
        use crate::app_config::{ClassId, ClassKeys};
        use crate::artifact::Artifact;
        use crate::workerd::config::{
            AppConfigInput, ClusterSettings, SocketBindings, WorkerInput,
            encode_preflighted_app_config, preflight_class_update,
        };
        use serde_json::json;
        use std::collections::BTreeSet;

        let mut main: Artifact = serde_json::from_value(json!({
            "module": {"name":"main.js", "content": r#"
import { WorkflowEntrypoint } from 'cloudflare:workers';
export class Counter {
  constructor(ctx) { this.ctx = ctx; }
  async fetch() { const n = ((await this.ctx.storage.get('n')) ?? 0) + 1; await this.ctx.storage.put('n', n); return new Response(String(n)); }
}
export class Flow extends WorkflowEntrypoint {
  async run() { await this.env.CACHE.put('workflow', 'ok'); return 'ok'; }
}
export default {
  async fetch(request, env) {
    const path = new URL(request.url).pathname;
    if (path === '/actor-id') return new Response(env.COUNTER.idFromName('smoke').toString());
    if (path === '/counter') return env.COUNTER.get(env.COUNTER.idFromName('smoke')).fetch(request);
    if (path.startsWith('/counter/')) return env.COUNTER.get(env.COUNTER.idFromString(path.slice(9))).fetch(request);
    if (path === '/kv-large') { const value = 'x'.repeat(70000); await env.CACHE.put('large', value); return new Response(String((await env.CACHE.get('large')).length)); }
    if (path === '/shared') { await env.CACHE.put('shared', 'shared-ok'); return env.COMPANION.fetch('https://companion/read'); }
    if (path === '/d1') { await env.DB.exec('CREATE TABLE IF NOT EXISTS smoke (n INTEGER)'); await env.DB.exec('INSERT INTO smoke VALUES (1)'); const row = await env.DB.prepare('SELECT COUNT(*) AS n FROM smoke').first(); return new Response(String(row.n)); }
    if (path === '/queue') { await env.QUEUE.send('queue-ok'); for (let i = 0; i < 100; i++) { const value = await env.CACHE.get('queue'); if (value) return new Response(value); await new Promise(resolve => setTimeout(resolve, 10)); } return new Response('queue-timeout', { status: 500 }); }
    if (path === '/workflow') { await env.FLOW.create({ id: 'fixture-workflow', params: {} }); for (let i = 0; i < 100; i++) { const value = await env.CACHE.get('workflow'); if (value) return new Response(value); await new Promise(resolve => setTimeout(resolve, 10)); } return new Response('workflow-timeout', { status: 500 }); }
    if (path === '/cron') return new Response((await env.CACHE.get('cron')) ?? 'pending');
    return new Response('launcher-ok');
  },
  async scheduled(_event, env) { await env.CACHE.put('cron', 'cron-ok'); },
};
"#},
            "config": {
                "compatibility_date":"2026-09-01",
                "durable_objects":{"bindings":[{"name":"COUNTER","class_name":"Counter"}]},
                "kv_namespaces":[{"binding":"CACHE","id":"shared-namespace"}],
                "d1_databases":[{"binding":"DB","database_id":"fixture-database","database_name":"fixture-database"}],
                "queues":{"producers":[{"binding":"QUEUE","queue":"fixture-queue"}]},
                "workflows":[{"binding":"FLOW","name":"fixture-flow","class_name":"Flow"}],
                "triggers":{"crons":["* * * * *"]},
                "services":[{"binding":"COMPANION","service":"companion"}]
            }
        })).unwrap();
        let mut companion: Artifact = serde_json::from_value(json!({
            "module": {"name":"companion.js", "content": r#"
export default {
  async fetch(request, env) { return new Response(await env.CACHE.get('shared') ?? 'missing'); },
  async queue(batch, env) { for (const message of batch.messages) await env.CACHE.put('queue', message.body); },
};
"#},
            "config": {
                "compatibility_date":"2026-09-01",
                "kv_namespaces":[{"binding":"CACHE","id":"shared-namespace"}],
                "queues":{"consumers":[{"queue":"fixture-queue","max_batch_size":1}]}
            }
        })).unwrap();
        if transfer_from.is_some() {
            main.config.insert(
                "durable_objects".into(),
                json!({"bindings":[
                    {"name":"COUNTER","class_name":"MovedCounter","script_name":"companion"}
                ]}),
            );
            companion.config.insert(
                "durable_objects".into(),
                json!({"bindings":[
                    {"name":"COUNTER","class_name":"MovedCounter"}
                ]}),
            );
            companion.config.insert("migrations".into(), json!([{
                "tag":"move-counter", "transferred_classes":[{"from":"Counter","from_script":app,"to":"MovedCounter"}]
            }]));
            companion.module.as_mut().unwrap().content.push_str(r#"
export class MovedCounter {
  constructor(ctx) { this.ctx = ctx; }
  async fetch() { const n = ((await this.ctx.storage.get('n')) ?? 0) + 1; await this.ctx.storage.put('n', n); return new Response(String(n)); }
}
"#);
        }
        let workers = [
            WorkerInput {
                script: app,
                artifact: &main,
            },
            WorkerInput {
                script: "companion",
                artifact: &companion,
            },
        ];
        let empty = ClassKeys::default();
        let classes = preflight_class_update(&workers, transfer_from.unwrap_or(&empty)).unwrap();
        if transfer_from.is_some() {
            assert_eq!(
                classes.assignments[&ClassId::new("companion", "MovedCounter")],
                format!("cells:v1:{}:{app}:Counter", app.len())
            );
        }
        encode_preflighted_app_config(
            &AppConfigInput {
                workers: &workers,
                assets_root: storage_root,
                secret_vars: &BTreeSet::new(),
            },
            &SocketBindings {
                public_name: "public".into(),
                public_service: app.into(),
                operator_name: "operator".into(),
                operator_service: app.into(),
                router: None,
            },
            &ClusterSettings {
                bucket: format!("s3://{bucket}/{app}"),
                bucket_options: vec![
                    format!("aws_endpoint={endpoint}"),
                    format!("aws_region={region}"),
                    format!("aws_credentials_file={}", credentials.path().display()),
                ],
                key: "launcher-fixture-cluster-secret-at-least-32-bytes".into(),
                storage_root: storage_root.into(),
                r2_store: None,
                console_api: None,
                metrics: None,
                // Real workerd refuses a V8 flag it doesn't know, so every fixture carries them.
                v8_flags: crate::workerd::config::heap_flags(256),
                outbound: None,
            },
            classes,
            &Default::default(),
            &Default::default(),
        )
        .expect("encode real App Config")
    }

    #[cfg(target_os = "linux")]
    async fn fixture_wait_ready(instance: &mut Instance) {
        match tokio::time::timeout(
            Duration::from_secs(31),
            instance.wait_ready(Duration::from_secs(30)),
        )
        .await
        {
            Ok(Ok(())) => {}
            Ok(Err(error)) => {
                let cause = match instance.child.try_wait() {
                    Ok(Some(status)) => instance.failure(status).await.to_string(),
                    Ok(None) => format!("{error}; events: {:?}", instance.listen_events()),
                    Err(wait_error) => format!("{error}; checking workerd exit: {wait_error}"),
                };
                panic!("workerd readiness failed: {cause}");
            }
            Err(error) => panic!("workerd readiness timed out: {error}"),
        }
    }

    #[cfg(target_os = "linux")]
    fn fixture_get(address: SocketAddr, path: &str) -> String {
        use std::io::{Read as _, Write as _};

        let mut stream = std::net::TcpStream::connect(address).unwrap();
        stream
            .set_read_timeout(Some(Duration::from_secs(2)))
            .unwrap();
        write!(
            stream,
            "GET {path} HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n"
        )
        .unwrap();
        let mut response = String::new();
        stream.read_to_string(&mut response).unwrap();
        response
    }

    #[cfg(target_os = "linux")]
    async fn fixture_wait_http(address: SocketAddr, path: &str, expected: &str) -> String {
        let deadline = tokio::time::Instant::now() + Duration::from_secs(75);
        loop {
            let response = fixture_get(address, path);
            if response.contains(expected) {
                return response;
            }
            assert!(
                tokio::time::Instant::now() < deadline,
                "GET {path} did not return {expected:?}: {response}"
            );
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
    }

    #[cfg(target_os = "linux")]
    #[tokio::test]
    #[ignore = "requires live SeaweedFS and pinned workerd; run explicitly in the Linux test shard"]
    async fn generated_app_config_runs_worker_durable_objects_and_bundled_services() {
        use std::io::{Read as _, Write as _};
        use std::os::unix::net::UnixStream as StdUnixStream;
        let fixture_bucket = fixture_bucket();
        let FixtureBucketCleanup {
            access_key,
            secret_key,
            endpoint,
            region,
            ..
        } = fixture_bucket.cleanup_data();
        let bucket = &fixture_bucket.name;
        let dir = tempfile::tempdir().unwrap();
        let app = format!("app-{}", std::process::id());
        let data_dir = dir.path().join("node");
        let credentials = CredentialsFile::new(
            &dir.path().join("credentials"),
            &access_key,
            &secret_key,
            None,
        )
        .unwrap();
        crate::workerd::config::prepare_storage_dirs(&data_dir).unwrap();
        let compiled = app_config_fixture(
            bucket,
            &app,
            &endpoint,
            &region,
            &credentials,
            &data_dir,
            None,
        );
        let generated_version = compiled.version.clone();
        eprintln!("generated App Config Version: {generated_version}");

        let (public_addr, cluster_addr) = fixture_ports();
        let sockets = InstanceSockets::bind(
            public_addr,
            &dir.path().join("operator"),
            "app.sock",
            cluster_addr,
        )
        .unwrap();
        let operator_path = dir.path().join("operator/app.sock");
        let program = crate::workerd::locate().unwrap();
        let mut instance = Instance::launch(InstanceSpec {
            program: program.clone(),
            config: compiled.bytes,
            confidential_config: false,
            data_dir,
            bucket: format!("s3://{bucket}/{app}"),
            region: region.clone(),
            credentials,
            ca_env: false,
            storage_access: None,
            sockets,
            socket_names: SocketNames {
                public: "public".into(),
                operator: "operator".into(),
            },
            sandbox: None,
            cgroup: None,
            metrics: None,
        })
        .await
        .unwrap();
        fixture_wait_ready(&mut instance).await;
        assert!(
            instance
                .listen_events()
                .iter()
                .any(|event| event.name == "public")
        );
        assert!(
            instance
                .listen_events()
                .iter()
                .any(|event| event.name == "operator")
        );

        let response = fixture_get(public_addr, "/");
        assert!(response.contains("launcher-ok"), "{response}");
        let counter = fixture_get(public_addr, "/counter");
        assert!(
            counter.contains("200 OK") && counter.contains("\r\n\r\n1"),
            "{counter}"
        );
        let actor_id = fixture_get(public_addr, "/actor-id");
        assert!(actor_id.contains("200 OK"), "{actor_id}");
        let (_, actor_id) = actor_id.split_once("\r\n\r\n").unwrap();
        assert_eq!(actor_id.len(), 64, "{actor_id}");
        let large_kv = fixture_get(public_addr, "/kv-large");
        assert!(
            large_kv.contains("200 OK") && large_kv.contains("\r\n\r\n70000"),
            "{large_kv}"
        );
        let shared = fixture_get(public_addr, "/shared");
        assert!(shared.contains("shared-ok"), "cross-Worker KV: {shared}");
        let d1 = fixture_get(public_addr, "/d1");
        assert!(
            d1.contains("200 OK") && d1.contains("\r\n\r\n1"),
            "D1: {d1}"
        );
        let queue = fixture_get(public_addr, "/queue");
        assert!(
            queue.contains("200 OK") && queue.contains("queue-ok"),
            "Queue delivery: {queue}"
        );
        let workflow = fixture_get(public_addr, "/workflow");
        assert!(
            workflow.contains("200 OK") && workflow.contains("\r\n\r\nok"),
            "Workflow execution: {workflow}"
        );
        let cron = fixture_wait_http(public_addr, "/cron", "cron-ok").await;
        assert!(cron.contains("200 OK"), "Cron scheduled callback: {cron}");
        let mut unix = StdUnixStream::connect(operator_path).unwrap();
        unix.set_read_timeout(Some(Duration::from_secs(2))).unwrap();
        unix.write_all(b"GET / HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n")
            .unwrap();
        let mut response = String::new();
        unix.read_to_string(&mut response).unwrap();
        assert!(response.contains("launcher-ok"), "{response}");
        assert!(instance.stop().await.unwrap().success());

        // Test the reusable update seam without enabling a second daemon Commit.
        // Another Worker must host the existing ID and its value on empty disk.
        let restarted_data_dir = dir.path().join("node-restarted");
        let restarted_credentials = CredentialsFile::new(
            &dir.path().join("credentials-restarted"),
            &access_key,
            &secret_key,
            None,
        )
        .unwrap();
        crate::workerd::config::prepare_storage_dirs(&restarted_data_dir).unwrap();
        let restarted_config = app_config_fixture(
            bucket,
            &app,
            &endpoint,
            &region,
            &restarted_credentials,
            &restarted_data_dir,
            Some(&compiled.class_keys),
        );
        assert_ne!(restarted_config.version, generated_version);
        eprintln!(
            "App Config Version after class transfer: {}",
            restarted_config.version
        );
        let restarted_sockets = InstanceSockets::bind(
            public_addr,
            &dir.path().join("operator"),
            "app.sock",
            cluster_addr,
        )
        .unwrap();
        let mut restarted = Instance::launch(InstanceSpec {
            program,
            config: restarted_config.bytes,
            confidential_config: false,
            data_dir: restarted_data_dir,
            bucket: format!("s3://{bucket}/{app}"),
            region,
            credentials: restarted_credentials,
            ca_env: false,
            storage_access: None,
            sockets: restarted_sockets,
            socket_names: SocketNames {
                public: "public".into(),
                operator: "operator".into(),
            },
            sandbox: None,
            cgroup: None,
            metrics: None,
        })
        .await
        .unwrap();
        fixture_wait_ready(&mut restarted).await;
        let greeting = fixture_get(public_addr, "/");
        assert!(greeting.contains("launcher-ok"), "{greeting}");
        let counter = fixture_get(public_addr, &format!("/counter/{actor_id}"));
        assert!(
            counter.contains("200 OK") && counter.contains("\r\n\r\n2"),
            "{counter}"
        );
        let large_kv = fixture_get(public_addr, "/kv-large");
        assert!(
            large_kv.contains("70000"),
            "KV BLOBS after restart: {large_kv}"
        );
        let d1 = fixture_get(public_addr, "/d1");
        assert!(
            d1.contains("200 OK") && d1.contains("\r\n\r\n2"),
            "D1 after restart: {d1}"
        );
        assert!(restarted.stop().await.unwrap().success());

        let cleanup = fixture_bucket.cleanup_data();
        let bucket_name = fixture_bucket.name.clone();
        drop(fixture_bucket);
        let buckets = cleanup.shell("s3.bucket.list").unwrap();
        assert!(
            !buckets.contains(&bucket_name),
            "fixture bucket {bucket_name} remained after cleanup: {buckets}"
        );
    }

    #[test]
    fn listener_binding_uses_private_operator_directory_and_unix_socket() {
        let dir = tempfile::tempdir().unwrap();
        let op_dir = dir.path().join("operator");
        // The cluster listener must sit right after the public port, and a bare
        // port + 1 is not reserved: another process may already hold it. Reserve
        // both while choosing, and retry the whole pair when a neighbour is taken
        // or another process takes either port between release and bind.
        let sockets = (0..100)
            .find_map(|_| {
                let public_probe = std::net::TcpListener::bind("127.0.0.1:0").ok()?;
                let public = public_probe.local_addr().ok()?;
                let cluster = SocketAddr::new(public.ip(), public.port().checked_add(1)?);
                let cluster_probe = std::net::TcpListener::bind(cluster).ok()?;
                drop((public_probe, cluster_probe));
                let _ = fs::remove_dir_all(&op_dir);
                let sockets =
                    InstanceSockets::bind(public, &op_dir, "instance.sock", cluster).ok()?;
                Some(sockets)
            })
            .expect("two adjacent free loopback ports");
        assert_eq!(fs::metadata(&op_dir).unwrap().mode() & 0o777, 0o700);
        assert_eq!(
            fs::metadata(op_dir.join("instance.sock")).unwrap().mode() & 0o777,
            0o600
        );
        assert!(sockets.public.local_addr().unwrap().port() > 0);
        assert!(sockets.operator_path.exists());
    }
}
