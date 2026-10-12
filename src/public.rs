//! organismd's public endpoint: a Cloudflare Tunnel (`cloudflared`) that
//! forwards the Organism's public hostnames to Pingap on loopback, which
//! routes each by its `Host` to the App's Node. organismd runs both as
//! children, like `tailscaled` (ADR 0009), started after the Bucket lease is
//! taken, killed with every Node on a fence and stopped after the Nodes
//! drain, so the operator installs nothing else.
//!
//! Every live App with a `public` setting gets one route, kept as Pingap's
//! own config files under `<dataDir>/public/pingap`, which Pingap reloads on
//! its own. A route proxies straight to the App's Node on its loopback
//! public port; when the Node's port changes, as on a Roll, only its route
//! follows it, and [`Public::unserved`] lets the Roll stop the old Node only
//! once Pingap has taken up the new port. An App whose delete is running
//! keeps its route while its Node drains, so the requests it accepted reach
//! their clients, and loses it only once the Node has stopped
//! ([`Public::remove_route`]).

use std::collections::{BTreeMap, BTreeSet};
use std::io::Write as _;
use std::os::unix::fs::{DirBuilderExt as _, MetadataExt as _, PermissionsExt as _};
use std::path::{Path, PathBuf};
use std::process::{ExitStatus, Stdio};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};

use anyhow::{Context, bail};
use serde::Serialize;
use tokio::process::{Child, Command};
use tokio::sync::{Notify, watch};
use tokio_util::sync::CancellationToken;

use crate::celld::{inherited_env, supervise};
use crate::config::PublicConfig;
use crate::daemon::check_owned_by_us;
use crate::log::pass_through;
use crate::supervisor::backoff::Backoff;

mod pingap;

/// How long Pingap may take to pick up a changed route: its config watch
/// and reload, with a margin. A Roll waits this long before the old Node
/// stops; a delete, before it answers.
const RELOAD_GRACE: Duration = pingap::RELOAD_GRACE;
/// How long a stopping child may take to exit before it is killed.
const STOP_GRACE: Duration = Duration::from_secs(10);
/// How soon a failed route write is tried again.
const RETRY_INTERVAL: Duration = Duration::from_secs(5);

/// A live App's route, as the supervisor hands it over.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Route {
    /// The App's effective public hostname.
    pub hostname: String,
    /// The public port of the App's Node, which Pingap proxies to on
    /// loopback.
    pub port: u16,
    /// The App is being deleted: its route is no longer added, but one
    /// Pingap already has stays, so the Node finishes the requests it
    /// accepted and their clients receive them, until
    /// [`Public::remove_route`] drops it.
    pub draining: bool,
}

/// The routes by App name: every live App with a public hostname, and the
/// Apps whose deletes are running, whose Nodes drain.
pub type Routes = BTreeMap<String, Route>;

/// The public endpoint as status reports it.
#[derive(Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct PublicView {
    /// Whether organismd runs the public endpoint.
    pub enabled: bool,
    /// The domains App hostnames sit under.
    pub domains: Vec<String>,
    /// Where Pingap listens, which the tunnel forwards to.
    pub listen: Option<String>,
    pub pingap: Option<ChildView>,
    pub cloudflared: Option<ChildView>,
    /// The latest failure to write the routes.
    pub error: Option<String>,
}

impl PublicView {
    pub fn disabled() -> Self {
        Self {
            enabled: false,
            domains: Vec::new(),
            listen: None,
            pingap: None,
            cloudflared: None,
            error: None,
        }
    }
}

/// One of the endpoint's processes, as status reports it.
#[derive(Clone, Default, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ChildView {
    pub pid: Option<u32>,
    /// How often it exited on its own and was started again.
    pub restarts: u32,
    /// Its latest exit or start failure.
    pub error: Option<String>,
}

/// An App's public endpoint in its view.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct AppPublicView {
    /// The App's hostname: the one it sets, else the default.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub hostname: Option<String>,
    /// `https://<hostname>`, while the Organism serves public endpoints.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub url: Option<String>,
}

impl AppPublicView {
    pub fn new(hostname: String) -> Self {
        Self {
            url: Some(format!("https://{hostname}")),
            hostname: Some(hostname),
        }
    }
}

/// Which child a [`ChildView`] belongs to.
#[derive(Clone, Copy)]
enum Kind {
    Pingap,
    Cloudflared,
}

impl Kind {
    fn name(self) -> &'static str {
        match self {
            Kind::Pingap => "pingap",
            Kind::Cloudflared => "cloudflared",
        }
    }
}

#[derive(Default)]
struct Diagnostics {
    pingap: ChildView,
    cloudflared: ChildView,
    error: Option<String>,
}

impl Diagnostics {
    fn child(&mut self, kind: Kind) -> &mut ChildView {
        match kind {
            Kind::Pingap => &mut self.pingap,
            Kind::Cloudflared => &mut self.cloudflared,
        }
    }
}

/// organismd's supervised Pingap and `cloudflared`.
pub struct Public {
    config: PublicConfig,
    /// `<dataDir>/public`, private to organismd.
    dir: PathBuf,
    /// The routes to keep; `None` until the supervisor first sets them, once
    /// the Registry is restored, so a starting daemon never mistakes "not
    /// restored yet" for "no Apps" and drops the routes Pingap still serves.
    routes: watch::Sender<Option<Routes>>,
    /// The ports Pingap may proxy each App's route to, by App: every port
    /// written since the last write's reload grace passed, then only that
    /// write's.
    served: watch::Sender<BTreeMap<String, BTreeSet<u16>>>,
    /// Held by whatever changes the route files: a reconcile pass or a
    /// removal. A pass reads the routes under it, so once a deleting App is
    /// unpublished no pass writes its route again after its removal.
    writes: tokio::sync::Mutex<()>,
    diagnostics: Mutex<Diagnostics>,
    /// Woken whenever the endpoint's state changes, so status subscribers
    /// see it without waiting for a sample.
    changed: OnceLock<Arc<Notify>>,
    /// Asks the supervision loops to stop their children gracefully.
    stop: CancellationToken,
    /// Asks them to kill their children at once.
    kill: CancellationToken,
    tasks: Mutex<Vec<tokio::task::JoinHandle<()>>>,
}

/// Refuses an endpoint organismd can't run, before the Bucket lease is
/// taken: a tunnel token file that isn't organismd's, isn't private (0600
/// or stricter) or is empty, and a Pingap or `cloudflared` that doesn't run.
pub fn check(config: &PublicConfig) -> anyhow::Result<()> {
    check_token_file(&config.tunnel_token_file)?;
    pingap::check_version()?;
    check_cloudflared()?;
    Ok(())
}

/// The token file must be organismd's alone: whoever reads the token runs
/// the tunnel.
fn check_token_file(path: &Path) -> anyhow::Result<()> {
    let what = format!("public.tunnelTokenFile {}", path.display());
    let metadata = check_private_file(path, &what)?;
    if metadata.len() == 0 {
        bail!("{what} is empty; it must hold the Cloudflare Tunnel's token");
    }
    Ok(())
}

/// Refuses a credential file, the setting `what`, unless it is a regular
/// file owned by organismd's uid that no one else may read.
pub fn check_private_file(path: &Path, what: &str) -> anyhow::Result<std::fs::Metadata> {
    let metadata = std::fs::metadata(path).with_context(|| format!("read {what}"))?;
    if !metadata.is_file() {
        bail!("{what} is not a file");
    }
    check_owned_by_us(&metadata, what)?;
    if metadata.mode() & 0o077 != 0 {
        bail!(
            "refusing {what}: its mode is {:o}, but only organismd's user may read it; chmod 600 it",
            metadata.mode() & 0o777
        );
    }
    Ok(metadata)
}

/// Refuses a `cloudflared` that doesn't run.
fn check_cloudflared() -> anyhow::Result<()> {
    let output = std::process::Command::new("cloudflared")
        .arg("--version")
        .output()
        .context("run `cloudflared --version`; is cloudflared on PATH?")?;
    if !output.status.success() {
        bail!(
            "`cloudflared --version` failed ({}): {}",
            output.status,
            String::from_utf8_lossy(&output.stderr).trim()
        );
    }
    Ok(())
}

impl Public {
    pub fn new(config: PublicConfig, data_dir: &Path) -> Self {
        Self {
            config,
            dir: data_dir.join("public"),
            routes: watch::channel(None).0,
            served: watch::channel(BTreeMap::new()).0,
            writes: tokio::sync::Mutex::new(()),
            diagnostics: Mutex::default(),
            changed: OnceLock::new(),
            stop: CancellationToken::new(),
            kill: CancellationToken::new(),
            tasks: Mutex::new(Vec::new()),
        }
    }

    /// The `public` config section.
    pub fn config(&self) -> &PublicConfig {
        &self.config
    }

    fn config_dir(&self) -> PathBuf {
        self.dir.join("pingap")
    }

    /// Starts supervising Pingap and `cloudflared`, each started again with
    /// backoff whenever it exits on its own, and keeping the routes.
    pub fn start(self: &Arc<Self>) {
        let tasks = vec![
            tokio::spawn(self.clone().supervise(Kind::Pingap)),
            tokio::spawn(self.clone().supervise(Kind::Cloudflared)),
            tokio::spawn(self.clone().keep_routes()),
        ];
        *self.tasks.lock().unwrap() = tasks;
    }

    /// Sets the routes to keep; the reconcile takes them up at once.
    pub fn set_routes(&self, routes: Routes) {
        self.routes.send_if_modified(|current| {
            let changed = current.as_ref() != Some(&routes);
            *current = Some(routes);
            changed
        });
    }

    /// Waits, up to `timeout`, until Pingap no longer proxies `app`'s route
    /// to `port`; returns whether it did. A route Pingap doesn't serve at
    /// all counts.
    pub async fn unserved(&self, app: &str, port: u16, timeout: Duration) -> bool {
        let mut served = self.served.subscribe();
        tokio::time::timeout(
            timeout,
            served.wait_for(|served| served.get(app).is_none_or(|ports| !ports.contains(&port))),
        )
        .await
        .is_ok_and(|waited| waited.is_ok())
    }

    /// Wakes `changed` whenever the endpoint's state changes.
    pub fn notify(&self, changed: Arc<Notify>) {
        let _ = self.changed.set(changed);
    }

    fn changed(&self) {
        if let Some(changed) = self.changed.get() {
            changed.notify_one();
        }
    }

    /// Drops the route of `app`, which is no longer live and whose Node has
    /// stopped, and waits out Pingap's reload: what a deleted App's cleanup
    /// does. A route that is already gone counts as removed.
    pub async fn remove_route(&self, app: &str) -> anyhow::Result<()> {
        {
            let _writing = self.writes.lock().await;
            if !pingap::remove(&self.config_dir(), &self.config.pingap.listen, app)? {
                return Ok(());
            }
        }
        tokio::time::sleep(RELOAD_GRACE).await;
        self.served.send_modify(|served| {
            served.remove(app);
        });
        self.diagnostics.lock().unwrap().error = None;
        println!("organismd: removed the public route of App {app}");
        Ok(())
    }

    /// Stops Pingap and `cloudflared` gracefully and waits for them to exit.
    /// Call it once the Nodes have stopped: until then every route stays in
    /// place, so the Apps' clients receive the responses to the requests the
    /// Nodes finish while celld turns new ones away with a 503. The route
    /// files stay, so a restarted organismd serves them again at once.
    pub async fn stop(&self) {
        println!("organismd: stopping the public endpoint");
        self.stop.cancel();
        self.join().await;
    }

    /// Kills Pingap and `cloudflared` at once, for when organismd loses the
    /// bucket.
    pub async fn kill(&self) {
        self.kill.cancel();
        self.join().await;
    }

    async fn join(&self) {
        let tasks = std::mem::take(&mut *self.tasks.lock().unwrap());
        for task in tasks {
            let _ = task.await;
        }
    }

    /// The endpoint as status reports it.
    pub fn view(&self) -> PublicView {
        let diagnostics = self.diagnostics.lock().unwrap();
        PublicView {
            enabled: true,
            domains: self.config.domains.clone(),
            listen: Some(self.config.pingap.listen.to_string()),
            pingap: Some(diagnostics.pingap.clone()),
            cloudflared: Some(diagnostics.cloudflared.clone()),
            error: diagnostics.error.clone(),
        }
    }

    async fn supervise(self: Arc<Self>, kind: Kind) {
        let mut backoff = Backoff::default();
        loop {
            let started = Instant::now();
            let exit = match self.spawn(kind) {
                Ok(child) => match self.run(kind, child).await {
                    Some(status) => format!("{} exited ({status})", kind.name()),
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
                let child = diagnostics.child(kind);
                child.pid = None;
                child.restarts += 1;
                child.error = Some(exit);
            }
            self.changed();
            tokio::select! {
                () = tokio::time::sleep(delay) => {}
                () = self.stop.cancelled() => return,
                () = self.kill.cancelled() => return,
            }
        }
    }

    /// Runs one child until it exits on its own, returning its exit status,
    /// or until it is stopped or killed, returning `None`.
    async fn run(&self, kind: Kind, mut child: Child) -> Option<ExitStatus> {
        self.diagnostics.lock().unwrap().child(kind).pid = child.id();
        self.changed();
        let exited = tokio::select! {
            status = child.wait() => Some(status.unwrap_or_else(|error| {
                eprintln!("organismd: wait for {}: {error}", kind.name());
                ExitStatus::default()
            })),
            () = self.kill.cancelled() => {
                let _ = child.kill().await;
                None
            }
            () = self.stop.cancelled() => {
                terminate(&mut child, &self.kill).await;
                println!("organismd: {} stopped", kind.name());
                None
            }
        };
        self.diagnostics.lock().unwrap().child(kind).pid = None;
        exited
    }

    fn spawn(&self, kind: Kind) -> anyhow::Result<Child> {
        // Each child's HOME is its own directory under `<dataDir>/public`,
        // so nothing it writes lands outside the data directory.
        let home = self.dir.join(kind.name());
        for dir in [&self.dir, &home] {
            std::fs::DirBuilder::new()
                .recursive(true)
                .mode(0o700)
                .create(dir)
                .with_context(|| format!("create {}", dir.display()))?;
        }
        let mut command = Command::new(kind.name());
        // None of organismd's credentials reach either child; the tunnel
        // reads its token from the file.
        command
            .env_clear()
            .envs(inherited_env().filter(|(key, _)| *key != "HOME"))
            .env("HOME", &home)
            .current_dir(&home)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true);
        match kind {
            Kind::Pingap => {
                pingap::prepare(&mut command, &self.config_dir(), &self.config.pingap.listen)?;
            }
            Kind::Cloudflared => {
                check_token_file(&self.config.tunnel_token_file)?;
                command
                    // cloudflared's metrics server would otherwise take a port of
                    // 20241-20245, inside the default celld.portRange.
                    .args([
                        "tunnel",
                        "--no-autoupdate",
                        "--metrics",
                        "127.0.0.1:0",
                        "run",
                    ])
                    .arg("--token-file")
                    .arg(&self.config.tunnel_token_file);
            }
        }
        // Dies with organismd even when it is SIGKILLed, so a Pingap left
        // behind never holds `pingap.listen` against the next organismd or
        // keeps serving a host that lost the lease. Unconfined: neither is
        // an App's code.
        supervise(&mut command, None);
        let mut child = command
            .spawn()
            .with_context(|| format!("start {}", kind.name()))?;
        let prefix = format!("{}:", kind.name());
        let stdout = child.stdout.take().expect("stdout is piped");
        let stderr = child.stderr.take().expect("stderr is piped");
        tokio::spawn(pass_through(stdout, prefix.clone(), false, |_| {}));
        tokio::spawn(pass_through(stderr, prefix, true, |_| {}));
        Ok(child)
    }

    /// Writes the routes whenever they change, after the first set arrives.
    /// A written port counts as served at once, and an old one stops
    /// counting only once Pingap's reload grace has passed with no newer
    /// write, so a Roll never stops a Node Pingap may still proxy to. A
    /// failed write is retried.
    async fn keep_routes(self: Arc<Self>) {
        let mut routes = self.routes.subscribe();
        let restored = tokio::select! {
            restored = routes.wait_for(Option::is_some) => restored.is_ok(),
            () = self.stop.cancelled() => return,
            () = self.kill.cancelled() => return,
        };
        if !restored {
            return;
        }
        loop {
            let written = {
                let _writing = self.writes.lock().await;
                // Read under the lock, so a removal that ran meanwhile isn't
                // undone by an older set.
                let wanted = routes.borrow_and_update().clone().unwrap_or_default();
                pingap::write(&self.config_dir(), &self.config.pingap.listen, &wanted)
                    .map(|()| wanted)
            };
            let error = match written {
                Ok(written) => {
                    self.served.send_modify(|served| {
                        for (app, route) in &written {
                            served.entry(app.clone()).or_default().insert(route.port);
                        }
                    });
                    // Pingap reads the files on its own schedule; a newer
                    // set is written at once and waits out a grace of its own.
                    tokio::select! {
                        () = tokio::time::sleep(RELOAD_GRACE) => self.settle(&written),
                        changed = routes.changed() => {
                            if changed.is_err() {
                                return;
                            }
                            continue;
                        }
                        () = self.stop.cancelled() => return,
                        () = self.kill.cancelled() => return,
                    }
                    None
                }
                Err(error) => {
                    let error = format!("write the public routes: {error:#}");
                    eprintln!("organismd: {error}; retrying");
                    Some(error)
                }
            };
            let retry = error.is_some();
            self.diagnostics.lock().unwrap().error = error;
            self.changed();
            tokio::select! {
                changed = routes.changed() => if changed.is_err() { return },
                () = tokio::time::sleep(RETRY_INTERVAL), if retry => {}
                () = self.stop.cancelled() => return,
                () = self.kill.cancelled() => return,
            }
        }
    }
}

impl Public {
    /// Marks exactly the `written` routes' ports served, once Pingap's
    /// reload grace has passed since they were written.
    fn settle(&self, written: &Routes) {
        let served: BTreeMap<String, BTreeSet<u16>> = (written.iter())
            .map(|(app, route)| (app.clone(), BTreeSet::from([route.port])))
            .collect();
        if *self.served.borrow() == served {
            return;
        }
        println!(
            "organismd: Pingap serves the public routes: {}",
            (written.iter())
                .map(|(app, route)| format!("{app} on {}", route.port))
                .collect::<Vec<_>>()
                .join(", ")
        );
        self.served.send_replace(served);
    }
}

/// Stops `child` with SIGTERM, then SIGKILL after [`STOP_GRACE`] or at once
/// should `kill` fire meanwhile.
async fn terminate(child: &mut Child, kill: &CancellationToken) {
    if let Some(pid) = child.id() {
        // SAFETY: kill has no memory-safety preconditions, and the child
        // isn't reaped yet, so its pid is still its own.
        unsafe {
            libc::kill(pid as libc::pid_t, libc::SIGTERM);
        }
    }
    tokio::select! {
        exited = tokio::time::timeout(STOP_GRACE, child.wait()) => {
            if exited.is_err() {
                let _ = child.kill().await;
            }
        }
        () = kill.cancelled() => {
            let _ = child.kill().await;
        }
    }
}

/// Writes `contents` to `path` so a reader sees the old file or the new one,
/// never part of either: through a private temporary file in the same
/// directory, flushed to disk and renamed over it.
fn write_atomic(path: &Path, contents: &[u8]) -> anyhow::Result<()> {
    let dir = path.parent().context("a file has a directory")?;
    let mut file = tempfile::Builder::new()
        .prefix(".organism-")
        .permissions(std::fs::Permissions::from_mode(0o600))
        .tempfile_in(dir)
        .with_context(|| format!("create a temporary file in {}", dir.display()))?;
    file.write_all(contents)
        .and_then(|()| file.as_file().sync_all())
        .with_context(|| format!("write {}", path.display()))?;
    file.persist(path)
        .with_context(|| format!("replace {}", path.display()))?;
    // The rename itself, so a crash can't bring the old file back.
    std::fs::File::open(dir)
        .and_then(|dir| dir.sync_all())
        .with_context(|| format!("sync {}", dir.display()))?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn replaces_a_file_whole() {
        let dir = tempfile::TempDir::new().unwrap();
        let path = dir.path().join("route.toml");
        write_atomic(&path, b"first").unwrap();
        write_atomic(&path, b"second").unwrap();
        assert_eq!(std::fs::read(&path).unwrap(), b"second");
        let mode = std::fs::metadata(&path).unwrap().mode() & 0o777;
        assert_eq!(mode, 0o600);
        let left: Vec<_> = std::fs::read_dir(dir.path()).unwrap().collect();
        assert_eq!(left.len(), 1, "no temporary file is left behind");
    }

    #[test]
    fn refuses_a_token_file_others_can_read() {
        let dir = tempfile::TempDir::new().unwrap();
        let path = dir.path().join("token");
        std::fs::write(&path, "token").unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o644)).unwrap();
        let error = check_token_file(&path).unwrap_err().to_string();
        assert!(error.contains("chmod 600"), "{error}");
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600)).unwrap();
        check_token_file(&path).unwrap();
        std::fs::write(&path, "").unwrap();
        let error = check_token_file(&path).unwrap_err().to_string();
        assert!(error.contains("is empty"), "{error}");
    }
}
