//! organismctl's side of the Unix-socket API.

pub mod apps;
pub mod tokens;

use std::collections::BTreeMap;
use std::io::Write;
use std::path::Path;

use anyhow::{Context, bail};
use base64::Engine as _;
use base64::engine::general_purpose::STANDARD as BASE64;
use http_body_util::BodyExt as _;
use hyper::{Method, StatusCode};
use serde::Deserialize;
use serde_json::json;
use tokio::net::UnixStream;

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Status {
    apps: Vec<App>,
    #[serde(default)]
    tailscale: Option<Tailscale>,
    #[serde(default)]
    public: Option<Public>,
    sandbox: Option<Sandbox>,
    #[serde(default)]
    storage_credentials: Option<Storage>,
    #[serde(default)]
    state_reseal: Option<StateReseal>,
    #[serde(default)]
    store_diagnose: Option<StoreDiagnosis>,
}

/// `celld diagnose`'s verdict on the store at startup.
#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct StoreDiagnosis {
    ok: bool,
    #[serde(default)]
    error: Option<String>,
}

/// The State reseal pass and the stacks whose secrets to rotate.
#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct StateReseal {
    state: String,
    #[serde(default)]
    error: Option<String>,
    #[serde(default)]
    rotate: Vec<serde_json::Value>,
}

/// Which bucket credentials Apps hold.
#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Storage {
    mode: String,
    backend: Option<String>,
}

/// Where an App's storage credentials stand.
#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct AppStorage {
    state: String,
    error: Option<String>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Sandbox {
    mode: String,
    abi: Option<u32>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Tailscale {
    enabled: bool,
    state: Option<String>,
    dns_name: Option<String>,
    magic_dns_suffix: Option<String>,
    #[serde(default)]
    tags: Vec<String>,
    restarts: u32,
    error: Option<String>,
    #[serde(default)]
    api_service: Option<Service>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct App {
    name: String,
    owner: Option<String>,
    managed_by: Option<ManagedBy>,
    memory_mb: Option<u64>,
    placement_weight: Option<u64>,
    #[serde(default)]
    env: BTreeMap<String, String>,
    #[serde(default)]
    workers: Vec<Worker>,
    artifact: Option<String>,
    deleting: bool,
    cleanup_error: Option<String>,
    cleanup_retry_remaining_ms: Option<u64>,
    start_error: Option<String>,
    rollback_error: Option<String>,
    #[serde(default)]
    migration_error: Option<String>,
    version: Option<String>,
    port: u16,
    #[serde(default)]
    converged: bool,
    nodes: Vec<Node>,
    roll: Option<Roll>,
    #[serde(default)]
    storage_credentials: Option<AppStorage>,
}

/// One Worker of an App's last Commit, and where it is exposed.
#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Worker {
    script: String,
    #[serde(default)]
    service: Option<WorkerService>,
    #[serde(default)]
    public: Option<WorkerPublic>,
    #[serde(default)]
    access: Option<WorkerAccess>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct WorkerAccess {
    mode: String,
    policy_count: usize,
    digest: String,
}

/// A Worker's own Tailscale Service: the tags it sets, and where it stands
/// while the App is live on a tailnet node.
#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct WorkerService {
    #[serde(default)]
    tags: Option<Vec<String>>,
    #[serde(flatten)]
    service: Option<Service>,
}

/// A Worker's public hostnames and their URLs.
#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct WorkerPublic {
    hostnames: Vec<String>,
    #[serde(default)]
    urls: Vec<String>,
}

/// The public endpoint's processes.
#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Public {
    enabled: bool,
    listen: Option<String>,
    pingap: Option<PublicChild>,
    cloudflared: Option<PublicChild>,
    error: Option<String>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct PublicChild {
    pid: Option<u32>,
    restarts: u32,
    error: Option<String>,
}

/// An App's Roll in progress, or the last one, should it have failed.
#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Roll {
    state: String,
    generation: u64,
    overcommit_mb: Option<u64>,
    error: Option<String>,
}

/// Where an App's Tailscale Service stands.
#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Service {
    service: String,
    url: Option<String>,
    state: String,
    error: Option<String>,
}

impl App {
    /// Where each of its Workers' Tailscale Services stands, in deploy
    /// order.
    fn services(&self) -> impl Iterator<Item = &Service> {
        (self.workers.iter()).filter_map(|worker| worker.service.as_ref()?.service.as_ref())
    }
}

#[derive(Deserialize)]
struct ManagedBy {
    stack: String,
    stage: String,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Node {
    name: String,
    pid: u32,
    public_port: u16,
    internal_port: Option<u16>,
    running: bool,
    healthy: bool,
    exit_code: Option<i32>,
    error: Option<String>,
    restarts: u32,
    uptime_seconds: Option<u64>,
    backoff: Option<Backoff>,
    celld: Option<Celld>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Backoff {
    delay_ms: u64,
    remaining_ms: u64,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Celld {
    owned_cells: Option<u64>,
    rss_bytes: Option<u64>,
}

pub async fn status(socket: &Path, json: bool) -> anyhow::Result<()> {
    let body = get(socket, "/status").await?;
    if json {
        println!("{}", String::from_utf8_lossy(&body));
        return Ok(());
    }
    let status: Status = serde_json::from_slice(&body).context("decode the status")?;
    print!("{}", render(&status));
    Ok(())
}

/// One line of organismd's streamed operator-command response.
#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
enum Frame {
    Stdout(String),
    Stderr(String),
    Exit(i32),
}

/// Runs `celld <args>` against the App's Fleet through organismd, copying
/// its output here as it arrives, and returns celld's exit code.
pub async fn celld(socket: &Path, app: &str, args: Vec<String>) -> anyhow::Result<i32> {
    let body = json!({ "args": args }).to_string().into();
    let path = format!("{}/celld", apps::app_path(app));
    let response = crate::http::send(
        connect(socket).await?,
        Method::POST,
        "organismd",
        &path,
        Some(body),
    )
    .await?;
    let status = response.status();
    let mut body = response.into_body();
    if !status.is_success() {
        let body = body.collect().await?.to_bytes();
        return Err(answered(status, &body));
    }
    let mut pending = Vec::new();
    while let Some(frame) = body.frame().await {
        let Ok(data) = frame?.into_data() else {
            continue;
        };
        pending.extend_from_slice(&data);
        while let Some(end) = pending.iter().position(|&byte| byte == b'\n') {
            let line: Vec<u8> = pending.drain(..=end).collect();
            let frame: Frame = serde_json::from_slice(&line).context("decode celld's output")?;
            match frame {
                Frame::Stdout(data) => write_all(&mut std::io::stdout().lock(), &data)?,
                Frame::Stderr(data) => write_all(&mut std::io::stderr().lock(), &data)?,
                Frame::Exit(code) => return Ok(code),
            }
        }
    }
    bail!("organismd closed the connection before celld exited")
}

fn write_all(out: &mut impl Write, data: &str) -> anyhow::Result<()> {
    let bytes = BASE64.decode(data).context("decode celld's output")?;
    out.write_all(&bytes)?;
    out.flush()?;
    Ok(())
}

async fn connect(socket: &Path) -> anyhow::Result<UnixStream> {
    UnixStream::connect(socket).await.with_context(|| {
        format!(
            "connect to organismd at {}; is `organismctl daemon` running?",
            socket.display()
        )
    })
}

async fn get(socket: &Path, path: &str) -> anyhow::Result<bytes::Bytes> {
    let stream = connect(socket).await?;
    success(crate::http::request(stream, Method::GET, "organismd", path, None).await?)
}

/// The body of a successful answer from organismd, else an error naming
/// the answer.
fn success((status, body): (StatusCode, bytes::Bytes)) -> anyhow::Result<bytes::Bytes> {
    if !status.is_success() {
        return Err(answered(status, &body));
    }
    Ok(body)
}

/// The error for an answer from organismd that wasn't the one asked for.
fn answered(status: StatusCode, body: &[u8]) -> anyhow::Error {
    anyhow::anyhow!(
        "organismd answered {status}: {}",
        String::from_utf8_lossy(body)
    )
}

/// How many characters of a Version the table shows.
const SHORT_VERSION: usize = 12;

fn render(status: &Status) -> String {
    let tailscale = status
        .tailscale
        .as_ref()
        .filter(|tailscale| tailscale.enabled)
        .map(render_tailscale)
        .unwrap_or_default();
    let public = status
        .public
        .as_ref()
        .filter(|public| public.enabled)
        .map(render_public)
        .unwrap_or_default();
    let sandbox = status
        .sandbox
        .as_ref()
        .map(render_sandbox)
        .unwrap_or_default();
    let storage = status
        .storage_credentials
        .as_ref()
        .map(render_storage)
        .unwrap_or_default();
    let reseal = status
        .state_reseal
        .as_ref()
        .map(render_reseal)
        .unwrap_or_default();
    let store = status
        .store_diagnose
        .as_ref()
        .map(render_store_diagnosis)
        .unwrap_or_default();
    if status.apps.is_empty() {
        return [
            "No Apps.\n".to_string(),
            store,
            sandbox,
            storage,
            reseal,
            tailscale,
            public,
        ]
        .into_iter()
        .filter(|section| !section.is_empty())
        .collect::<Vec<_>>()
        .join("\n");
    }
    let mut apps = vec![["APP", "VERSION", "CONVERGED"].map(String::from)];
    for app in &status.apps {
        let name = if app.deleting {
            format!("{} (deleting)", app.name)
        } else {
            app.name.clone()
        };
        apps.push([
            name,
            app.version.as_deref().map_or_else(
                || "-".to_string(),
                |version| version.chars().take(SHORT_VERSION).collect(),
            ),
            if app.converged { "yes" } else { "no" }.to_string(),
        ]);
    }
    let nodes = node_table(&status.apps);
    let errors = node_errors(&status.apps);
    let cleanup: String = status
        .apps
        .iter()
        .filter(|app| app.deleting)
        .filter_map(|app| {
            let error = app.cleanup_error.as_ref()?;
            let next = cleanup_retry(app.cleanup_retry_remaining_ms);
            Some(format!("{}: cleanup failed: {error}; {next}\n", app.name))
        })
        .collect();
    [
        table(&apps),
        nodes,
        services(&status.apps),
        errors,
        cleanup,
        store,
        sandbox,
        storage,
        reseal,
        tailscale,
        public,
    ]
    .into_iter()
    .filter(|section| !section.is_empty())
    .collect::<Vec<_>>()
    .join("\n")
}

/// A failed store diagnosis; nothing when the store passed.
fn render_store_diagnosis(diagnosis: &StoreDiagnosis) -> String {
    if diagnosis.ok {
        return String::new();
    }
    format!(
        "Store diagnosis: failed: {}\n",
        diagnosis.error.as_deref().unwrap_or("no reason given")
    )
}

/// Where the State reseal pass stands and how many stacks' secrets to
/// rotate; `--json` names them.
fn render_reseal(reseal: &StateReseal) -> String {
    let mut text = match reseal.rotate.len() {
        0 => format!("State reseal: {}\n", reseal.state),
        stacks => format!(
            "State reseal: {}; rotate the secrets of {stacks} stack{} (organismctl status --json for names)\n",
            reseal.state,
            if stacks == 1 { "" } else { "s" }
        ),
    };
    if let Some(error) = &reseal.error {
        text.push_str(&format!("  State reseal error: {error}\n"));
    }
    text
}

/// The public endpoint: where Pingap listens, each process's pid (or that
/// it isn't running) and restarts, then the latest errors.
fn render_public(public: &Public) -> String {
    let child = |name: &str, child: Option<&PublicChild>| {
        let Some(child) = child else {
            return format!("{name} unknown");
        };
        let mut part = match child.pid {
            Some(pid) => format!("{name} pid {pid}"),
            None => format!("{name} not running"),
        };
        if child.restarts > 0 {
            part.push_str(&format!(", {} restarts", child.restarts));
        }
        part
    };
    let mut text = format!(
        "Public: Pingap on {} ({}; {})\n",
        public.listen.as_deref().unwrap_or("-"),
        child("pingap", public.pingap.as_ref()),
        child("cloudflared", public.cloudflared.as_ref()),
    );
    let errors = [
        (
            "pingap",
            public
                .pingap
                .as_ref()
                .and_then(|child| child.error.as_ref()),
        ),
        (
            "cloudflared",
            public
                .cloudflared
                .as_ref()
                .and_then(|child| child.error.as_ref()),
        ),
        ("routes", public.error.as_ref()),
    ];
    for (what, error) in errors {
        if let Some(error) = error {
            text.push_str(&format!("  {what} error: {error}\n"));
        }
    }
    text
}

/// Which bucket credentials Apps hold, with a warning when they hold
/// organismd's own.
fn render_storage(storage: &Storage) -> String {
    match (storage.mode.as_str(), &storage.backend) {
        ("shared", _) => "Storage credentials: shared (warning: every App holds organismd's own bucket credentials)\n".to_string(),
        (mode, Some(backend)) => format!("Storage credentials: {mode} ({backend})\n"),
        (mode, None) => format!("Storage credentials: {mode}\n"),
    }
}

/// How every Node is confined, with a warning when it isn't.
fn render_sandbox(sandbox: &Sandbox) -> String {
    match (sandbox.mode.as_str(), sandbox.abi) {
        ("landlock", Some(abi)) => format!("Sandbox: landlock (ABI {abi})\n"),
        ("none", _) => {
            "Sandbox: none (warning: Nodes run unconfined, with organismd's uid)\n".to_string()
        }
        (mode, _) => format!("Sandbox: {mode}\n"),
    }
}

/// organismd's tailnet node: its state, name, tags and tailnet, then its
/// latest error.
fn render_tailscale(tailscale: &Tailscale) -> String {
    let mut line = format!(
        "Tailscale: {}",
        tailscale.state.as_deref().unwrap_or("unreachable")
    );
    if let Some(name) = &tailscale.dns_name {
        line.push_str(&format!(" as {name}"));
    }
    if !tailscale.tags.is_empty() {
        line.push_str(&format!(" ({})", tailscale.tags.join(", ")));
    }
    if let Some(suffix) = &tailscale.magic_dns_suffix {
        line.push_str(&format!(" on {suffix}"));
    }
    if tailscale.restarts > 0 {
        line.push_str(&format!(", {} restarts", tailscale.restarts));
    }
    line.push('\n');
    if let Some(error) = &tailscale.error {
        line.push_str(&format!("Tailscale error: {error}\n"));
    }
    if let Some(api) = &tailscale.api_service {
        line.push_str(&format!("API Service: {} {}", api.service, api.state));
        if let Some(url) = &api.url {
            line.push_str(&format!(" at {url}"));
        }
        line.push('\n');
        if let Some(error) = &api.error {
            line.push_str(&format!("API Service error: {error}\n"));
        }
    }
    line
}

/// Each App's Tailscale Services, one per Worker that has one, then the
/// latest error of each that has one; nothing when no App has a service.
fn services(apps: &[App]) -> String {
    let services: Vec<(&App, &Service)> = apps
        .iter()
        .flat_map(|app| app.services().map(move |service| (app, service)))
        .collect();
    if services.is_empty() {
        return String::new();
    }
    let mut rows = vec![["APP", "SERVICE", "STATE", "URL"].map(String::from)];
    for (app, service) in &services {
        rows.push([
            app.name.clone(),
            service.service.clone(),
            service.state.clone(),
            optional(service.url.as_deref()),
        ]);
    }
    let errors: String = services
        .iter()
        .filter_map(|(app, service)| {
            let error = service.error.as_ref()?;
            Some(format!("{}: {}: {error}\n", app.name, service.service))
        })
        .collect();
    format!("{}{errors}", table(&rows))
}

fn node_table(apps: &[App]) -> String {
    let mut nodes = vec![
        [
            "NODE", "PID", "PUBLIC", "INTERNAL", "STATE", "UPTIME", "RESTARTS", "CELLS", "RSS",
        ]
        .map(String::from),
    ];
    for app in apps {
        for node in &app.nodes {
            let celld = node.celld.as_ref();
            nodes.push([
                format!("{}/{}", app.name, node.name),
                node.pid.to_string(),
                node.public_port.to_string(),
                optional(node.internal_port),
                state(node, app.version.is_some()),
                optional(node.uptime_seconds.map(duration)),
                node.restarts.to_string(),
                optional(celld.and_then(|celld| celld.owned_cells)),
                optional(celld.and_then(|celld| celld.rss_bytes).map(mebibytes)),
            ]);
        }
    }
    table(&nodes)
}

fn node_errors(apps: &[App]) -> String {
    apps.iter()
        .flat_map(|app| {
            let start = (app.start_error.as_ref())
                .map(|error| format!("{}: start failed: {error}\n", app.name));
            let rollback = (app.rollback_error.as_ref())
                .map(|error| format!("{}: rollback failed: {error}\n", app.name));
            let migration = (app.migration_error.as_ref())
                .map(|error| format!("{}: migration failed: {error}\n", app.name));
            let storage = (app.storage_credentials.as_ref()).and_then(|storage| {
                let error = storage.error.as_ref()?;
                Some(format!(
                    "{}: storage credentials {}: {error}\n",
                    app.name, storage.state
                ))
            });
            let roll = app.roll.as_ref().map(|roll| match roll.state.as_str() {
                "rolling" => {
                    let over = (roll.overcommit_mb)
                        .map(|mb| format!(", {mb} MB over the memory budget meanwhile"))
                        .unwrap_or_default();
                    format!("{}: rolling to Node {}{over}\n", app.name, roll.generation)
                }
                _ => format!(
                    "{}: Roll to Node {} failed: {}\n",
                    app.name,
                    roll.generation,
                    roll.error.as_deref().unwrap_or("unknown")
                ),
            });
            start
                .into_iter()
                .chain(rollback)
                .chain(migration)
                .chain(storage)
                .chain(roll)
                .chain(app.nodes.iter().filter_map(move |node| {
                    let error = node.error.as_ref()?;
                    Some(format!("{}/{}: {error}\n", app.name, node.name))
                }))
        })
        .collect()
}

/// What the Node is doing, as a word or a short phrase.
fn state(node: &Node, deployed: bool) -> String {
    if node.running {
        return match (node.healthy, deployed) {
            (true, _) => "healthy",
            (false, true) => "unhealthy",
            // celld serves nothing, health included, before a Deployment.
            (false, false) => "no Deployment",
        }
        .to_string();
    }
    if let Some(backoff) = &node.backoff {
        return format!(
            "restarting in {} (backoff {})",
            duration_ms(backoff.remaining_ms),
            duration_ms(backoff.delay_ms)
        );
    }
    match node.exit_code {
        Some(code) => format!("exited ({code})"),
        None => "exited".to_string(),
    }
}

fn optional(value: Option<impl ToString>) -> String {
    value.map_or_else(|| "-".to_string(), |value| value.to_string())
}

fn duration(seconds: u64) -> String {
    match seconds {
        ..60 => format!("{seconds}s"),
        60..3600 => format!("{}m{}s", seconds / 60, seconds % 60),
        3600..86400 => format!("{}h{}m", seconds / 3600, seconds % 3600 / 60),
        _ => format!("{}d{}h", seconds / 86400, seconds % 86400 / 3600),
    }
}

/// A span of milliseconds, rounded up to whole seconds.
fn duration_ms(milliseconds: u64) -> String {
    duration(milliseconds.div_ceil(1000))
}

/// When a deleting App's cleanup is retried, `remaining` milliseconds from
/// now.
fn retry_in(remaining: u64) -> String {
    format!("retry in {}", duration_ms(remaining))
}

/// When a deleting App's cleanup is retried, if it is.
fn cleanup_retry(remaining: Option<u64>) -> String {
    remaining.map_or_else(|| "no retry scheduled".to_string(), retry_in)
}

fn mebibytes(bytes: u64) -> String {
    format!("{}MiB", bytes.div_ceil(1024 * 1024))
}

/// Lays out rows in left-aligned columns under their header.
fn table<const N: usize>(rows: &[[String; N]]) -> String {
    let widths: Vec<usize> = (0..N)
        .map(|column| {
            rows.iter()
                .map(|row| row[column].chars().count())
                .max()
                .unwrap_or(0)
        })
        .collect();
    rows.iter()
        .map(|row| {
            let cells: Vec<String> = row
                .iter()
                .zip(&widths)
                .map(|(cell, width)| format!("{cell:<width$}"))
                .collect();
            format!("{}\n", cells.join("  ").trim_end())
        })
        .collect()
}
