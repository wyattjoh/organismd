//! Operator management of existing Apps over organismd's Unix socket.

use std::io::{IsTerminal as _, Write as _};
use std::path::Path;
use std::time::Duration;

use anyhow::{Context as _, bail};
use bytes::Bytes;
use clap::{Args, Subcommand};
use hyper::{Method, StatusCode};
use percent_encoding::{NON_ALPHANUMERIC, utf8_percent_encode};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};

use crate::metrics::is_unprintable;

#[derive(Subcommand)]
pub enum Command {
    /// Show an App's settings, Instance, and deletion state.
    Show {
        name: String,
        /// Print the API response as JSON.
        #[arg(long)]
        json: bool,
    },
    /// List an App's errors by type, with their cleaned messages.
    Errors {
        name: String,
        /// How far back to add them up.
        #[arg(long, default_value = "24h", value_parser = ["24h", "7d", "30d"])]
        range: String,
        /// Print them as JSON.
        #[arg(long)]
        json: bool,
    },
    /// Print the committed configuration, Version, and Artifact as JSON.
    Config {
        name: String,
        /// Print compact JSON instead of pretty JSON.
        #[arg(long)]
        json: bool,
    },
    /// Change an App's settings; a supplied environment replaces the whole field.
    Update {
        name: String,
        #[command(flatten)]
        changes: Update,
        /// Print the updated App as JSON.
        #[arg(long)]
        json: bool,
    },
    /// Issue an App new storage credentials, Roll it onto them, then revoke
    /// its old ones.
    RotateStorageCredentials {
        name: String,
        /// Print the App as JSON.
        #[arg(long)]
        json: bool,
    },
    /// Permanently delete an App, its Prefix, and all its persistent data.
    Delete {
        name: String,
        /// Confirm destructive deletion without an interactive prompt.
        #[arg(long)]
        yes: bool,
    },
}

#[derive(Args)]
#[group(id = "changes", required = true, multiple = true)]
pub struct Update {
    /// The Instance's memory limit in MB, or auto to restore automatic sharing.
    #[arg(long, value_name = "MB|auto", value_parser = parse_limit)]
    memory_mb: Option<Limit>,
    /// Record the App's requests (ADR 0036). Changing it Rolls the App.
    #[arg(long, value_name = "on|off", value_parser = parse_switch)]
    record_requests: Option<bool>,
    /// Refuse to delete the App until this is turned off again.
    #[arg(long, value_name = "on|off", value_parser = parse_switch)]
    protect: Option<bool>,
    /// Warn when the App stores more than this many MB, or none to stop.
    #[arg(long, value_name = "MB|none", value_parser = parse_warn_at)]
    storage_warn_at_mb: Option<WarnAt>,
    /// Replace the whole App environment; repeat for each variable to keep.
    #[arg(long, value_name = "KEY=VALUE", value_parser = parse_env, conflicts_with = "clear_env")]
    env: Vec<(String, String)>,
    /// Remove every App-specific environment variable.
    #[arg(long)]
    clear_env: bool,
}

/// A storage warning limit; `None` removes it.
#[derive(Clone)]
struct WarnAt(Option<u64>);

fn parse_warn_at(value: &str) -> Result<WarnAt, String> {
    if value == "none" {
        return Ok(WarnAt(None));
    }
    match value.parse::<u64>() {
        Ok(value) if value > 0 => Ok(WarnAt(Some(value))),
        _ => Err("storageWarnAtMb must be a whole number of MB greater than 0, or none".into()),
    }
}

#[derive(Clone)]
enum Limit {
    Auto,
    Explicit(u64),
}

fn parse_limit(value: &str) -> Result<Limit, String> {
    if value == "auto" {
        return Ok(Limit::Auto);
    }
    match value.parse::<u64>() {
        Ok(limit) if limit > 0 => Ok(Limit::Explicit(limit)),
        _ => Err("use a positive integer or auto".into()),
    }
}

fn parse_switch(value: &str) -> Result<bool, String> {
    match value {
        "on" => Ok(true),
        "off" => Ok(false),
        _ => Err("use on or off".into()),
    }
}

fn parse_env(value: &str) -> Result<(String, String), String> {
    let Some((key, value)) = value.split_once('=') else {
        return Err("use KEY=VALUE".into());
    };
    if key.is_empty() || key.contains('\0') || value.contains('\0') {
        return Err("use a nonempty environment key and a value without NUL bytes".into());
    }
    Ok((key.to_string(), value.to_string()))
}

impl Update {
    fn patch(self) -> anyhow::Result<Value> {
        let mut patch = Map::new();
        if let Some(limit) = self.memory_mb {
            let value = match limit {
                Limit::Auto => Value::Null,
                Limit::Explicit(value) => json!(value),
            };
            patch.insert("memoryMb".into(), value);
        }
        if let Some(record) = self.record_requests {
            patch.insert("recordRequests".into(), json!(record));
        }
        if let Some(protect) = self.protect {
            patch.insert("protect".into(), json!(protect));
        }
        if let Some(WarnAt(limit)) = self.storage_warn_at_mb {
            patch.insert("storageWarnAtMb".into(), json!(limit));
        }
        if self.clear_env || !self.env.is_empty() {
            let mut env = Map::new();
            for (key, value) in self.env {
                if env.insert(key.clone(), json!(value)).is_some() {
                    bail!("--env repeats key {key}; specify each key once");
                }
            }
            patch.insert("env".into(), Value::Object(env));
        }
        Ok(Value::Object(patch))
    }
}

pub async fn run(socket: &Path, timeout: Duration, command: Command) -> anyhow::Result<()> {
    match command {
        Command::Show { name, json } => {
            let path = app_path(&name);
            let body = request(socket, timeout, Method::GET, &path, None).await?;
            print_app(&body, json)
        }
        Command::Errors { name, range, json } => {
            let path = format!("{}/metrics?range={range}", app_path(&name));
            let body = request(socket, timeout, Method::GET, &path, None).await?;
            let errors = errors(&body)?;
            if json {
                let answer = json!({"app": name, "range": range, "errors": errors});
                println!("{answer}");
            } else {
                print!("{}", error_tables(&errors, &range));
            }
            Ok(())
        }
        Command::Config { name, json } => {
            let path = format!("{}/config", app_path(&name));
            let body = request(socket, timeout, Method::GET, &path, None).await?;
            print_json(&body, json)
        }
        Command::Update {
            name,
            changes,
            json,
        } => {
            let path = app_path(&name);
            let body = request(
                socket,
                timeout,
                Method::PATCH,
                &path,
                Some(changes.patch()?),
            )
            .await
            .map_err(|error| {
                // organismd finishes the change whatever becomes of this
                // request; a Roll may take longer than the deadline.
                match error.downcast_ref::<tokio::time::error::Elapsed>() {
                    Some(_) => error.context(format!(
                        "organismd may still be rolling the change out; see `organismctl app show {name}` for its Roll, or raise --timeout-seconds above rollTimeoutSeconds"
                    )),
                    None => error,
                }
            })?;
            print_app(&body, json)
        }
        Command::RotateStorageCredentials { name, json } => {
            let path = format!("{}/storage-credentials/rotate", app_path(&name));
            let body = request(socket, timeout, Method::POST, &path, None)
                .await
                .map_err(|error| match error.downcast_ref::<tokio::time::error::Elapsed>() {
                    Some(_) => error.context(format!(
                        "organismd may still be rotating the credentials; see `organismctl app show {name}` for its Roll, or raise --timeout-seconds above rollTimeoutSeconds"
                    )),
                    None => error,
                })?;
            print_app(&body, json)
        }
        Command::Delete { name, yes } => delete(socket, timeout, &name, yes).await,
    }
}

/// The errors of a metrics answer. A type and a message are the App's text,
/// so what a terminal would act on is taken out of them again here.
#[derive(Deserialize, Serialize)]
struct Errors {
    types: Vec<ErrorCount>,
    #[serde(skip_serializing_if = "Option::is_none")]
    messages: Option<Vec<ErrorCount>>,
}

#[derive(Deserialize, Serialize)]
struct ErrorCount {
    #[serde(rename = "type")]
    kind: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    message: Option<String>,
    count: u64,
}

fn errors(body: &[u8]) -> anyhow::Result<Errors> {
    #[derive(Deserialize)]
    struct Answer {
        errors: Errors,
    }
    let mut errors = serde_json::from_slice::<Answer>(body)
        .context("decode the App's errors")?
        .errors;
    let printable = |text: &mut String| *text = text.replace(is_unprintable, "\u{fffd}");
    for entry in errors
        .types
        .iter_mut()
        .chain(errors.messages.iter_mut().flatten())
    {
        printable(&mut entry.kind);
        if let Some(message) = &mut entry.message {
            printable(message);
        }
    }
    Ok(errors)
}

fn error_tables(errors: &Errors, range: &str) -> String {
    if errors.types.is_empty() {
        return format!("No errors in the last {range}.\n");
    }
    let mut types = vec![["COUNT".into(), "TYPE".into()]];
    types.extend((errors.types.iter()).map(|entry| [entry.count.to_string(), entry.kind.clone()]));
    let mut output = super::table(&types);
    let messages = errors.messages.as_deref().unwrap_or_default();
    if !messages.is_empty() {
        let mut rows = vec![["COUNT".into(), "TYPE".into(), "MESSAGE".into()]];
        rows.extend(messages.iter().map(|entry| {
            let message = entry.message.clone().unwrap_or_default();
            [entry.count.to_string(), entry.kind.clone(), message]
        }));
        output.push('\n');
        output.push_str(&super::table(&rows));
    }
    output
}

pub(super) fn print_json(body: &[u8], compact: bool) -> anyhow::Result<()> {
    let value: Value = serde_json::from_slice(body).context("decode the API response")?;
    if compact {
        println!("{value}");
    } else {
        println!("{}", serde_json::to_string_pretty(&value)?);
    }
    Ok(())
}

fn print_app(body: &[u8], json: bool) -> anyhow::Result<()> {
    if json {
        return print_json(body, true);
    }
    let app: super::App = serde_json::from_slice(body).context("decode the App")?;
    let managed = app.managed_by.as_ref().map_or_else(
        || "-".into(),
        |managed| format!("{} / {}", managed.stack, managed.stage),
    );
    let mut fields = vec![
        ["APP".into(), app.name.clone()],
        [
            "STATE".into(),
            if app.deleting { "deleting" } else { "active" }.into(),
        ],
        ["PORT".into(), app.port.to_string()],
        ["VERSION".into(), super::optional(app.version.as_deref())],
        ["ARTIFACT".into(), super::optional(app.artifact.as_deref())],
        ["OWNER".into(), super::optional(app.owner.as_deref())],
        ["MANAGED BY".into(), managed],
        [
            "MEMORY MB / NODE".into(),
            app.memory_mb
                .map_or_else(|| "auto".into(), |value| value.to_string()),
        ],
        ["STORAGE".into(), super::stored_with_warning(&app)],
        [
            "STORAGE WARN AT MB".into(),
            app.storage_warn_at_mb
                .map_or_else(|| "none".into(), |value| value.to_string()),
        ],
        [
            "RECORD REQUESTS".into(),
            super::optional(app.record_requests.map(|on| if on { "on" } else { "off" })),
        ],
        [
            "PROTECT".into(),
            if app.protect { "on" } else { "off" }.into(),
        ],
        [
            "ENV KEYS".into(),
            app.env.keys().cloned().collect::<Vec<_>>().join(","),
        ],
    ];
    if let Some(machine) = &app.machine {
        fields.push(["MACHINE".into(), machine.name.clone()]);
        fields.push(["MACHINE STATE".into(), machine.state.clone()]);
        fields.push(["MACHINE TAGS".into(), machine.tags.join(",")]);
        fields.push([
            "MACHINE URL".into(),
            super::optional(machine.url.as_deref()),
        ]);
        if let Some(error) = &machine.error {
            fields.push(["MACHINE ERROR".into(), error.clone()]);
        }
        let copy = match machine.copy.as_deref() {
            Some("unavailable") => "no copy (organismd has no secrets identity)",
            _ => machine.copy_state(),
        };
        fields.push(["MACHINE COPY".into(), copy.to_string()]);
        if let Some(error) = &machine.copy_error {
            fields.push(["MACHINE COPY ERROR".into(), error.clone()]);
        }
    }
    for worker in &app.workers {
        fields.push(["WORKER".into(), worker.script.clone()]);
        if let Some(access) = &worker.access {
            fields.push(["WORKER ACCESS".into(), access.mode.clone()]);
            fields.push([
                "ACCESS POLICY COUNT".into(),
                access.policy_count.to_string(),
            ]);
            fields.push(["ACCESS DIGEST".into(), access.digest.clone()]);
        }
        let service = worker.service.as_ref();
        if let Some(tags) = service.and_then(|service| service.tags.as_ref()) {
            fields.push(["SERVICE TAGS".into(), tags.join(",")]);
        }
        if let Some(service) = service.and_then(|service| service.service.as_ref()) {
            fields.push(["TAILSCALE SERVICE".into(), service.service.clone()]);
            fields.push(["SERVICE STATE".into(), service.state.clone()]);
            fields.push([
                "SERVICE URL".into(),
                super::optional(service.url.as_deref()),
            ]);
            if let Some(error) = &service.error {
                fields.push(["SERVICE ERROR".into(), error.clone()]);
            }
        }
        if let Some(public) = &worker.public {
            fields.push(["PUBLIC HOSTNAMES".into(), public.hostnames.join(",")]);
            fields.push(["PUBLIC URLS".into(), public.urls.join(",")]);
        }
    }
    if let Some(storage) = &app.storage_credentials {
        fields.push(["STORAGE CREDENTIALS".into(), storage.state.clone()]);
        if let Some(error) = &storage.error {
            fields.push(["STORAGE CREDENTIALS ERROR".into(), error.clone()]);
        }
    }
    if let Some(outbound) = &app.outbound {
        fields.push(["OUTBOUND FILTER".into(), outbound.state()]);
        if let Some(refused) = outbound.refused() {
            fields.push(["OUTBOUND REFUSED".into(), refused]);
        }
    }
    if let Some(copying) = &app.copying {
        fields.push(["COPYING".into(), copying.summary()]);
    }
    if let Some(error) = &app.start_error {
        fields.push(["START ERROR".into(), error.clone()]);
    }
    if let Some(error) = &app.rollback_error {
        fields.push(["ROLLBACK ERROR".into(), error.clone()]);
    }
    if let Some(error) = &app.migration_error {
        fields.push(["MIGRATION ERROR".into(), error.clone()]);
    }
    if app.deleting {
        if let Some(error) = &app.cleanup_error {
            fields.push(["CLEANUP ERROR".into(), error.clone()]);
        }
        fields.push([
            "CLEANUP RETRY".into(),
            super::cleanup_retry(app.cleanup_retry_remaining_ms),
        ]);
    }
    let apps = std::slice::from_ref(&app);
    print!("{}\n{}", super::table(&fields), super::instance_table(apps));
    print!("{}", super::instance_errors(apps));
    Ok(())
}

async fn delete(socket: &Path, timeout: Duration, name: &str, yes: bool) -> anyhow::Result<()> {
    if !yes && !std::io::stdin().is_terminal() {
        bail!(
            "deleting an App requires interactive confirmation; pass --yes to confirm noninteractively"
        );
    }
    let path = app_path(name);
    let body = request(socket, timeout, Method::GET, &path, None).await?;
    let app: super::App = serde_json::from_slice(&body).context("decode the App")?;
    eprintln!(
        "Permanently delete App {name}, its entire Prefix, and all its persistent data. There is no keep-data mode."
    );
    if let Some(managed) = &app.managed_by {
        eprintln!(
            "Managed by Stack {} / stage {}; this does not update the Stack's state.",
            managed.stack, managed.stage
        );
    }
    if !yes {
        eprint!("Type the App name {name:?} to confirm: ");
        std::io::stderr().flush()?;
        let mut confirmation = String::new();
        std::io::stdin().read_line(&mut confirmation)?;
        if confirmation.trim_end_matches(['\r', '\n']) != name {
            bail!("confirmation did not match; no DELETE was sent");
        }
    }
    let deleted = match raw_request(socket, timeout, Method::DELETE, &path, None).await {
        Ok((StatusCode::NO_CONTENT, _)) => Ok(()),
        Ok((status, body)) => Err(super::answered(status, &body)),
        Err(error) => Err(error),
    };
    if let Err(error) = deleted {
        // A timed-out or failed DELETE can still have become irreversible.
        // Observe once; never send another destructive request automatically.
        let state = deletion_state(socket, timeout.min(Duration::from_secs(5)), &path).await;
        return Err(error.context(state));
    }
    println!("Deleted App {name} and its persistent data.");
    Ok(())
}

async fn deletion_state(socket: &Path, timeout: Duration, path: &str) -> String {
    let response = raw_request(socket, timeout, Method::GET, path, None).await;
    let app = match response {
        Ok((StatusCode::NOT_FOUND, _)) => {
            return "App is no longer present, but DELETE did not return confirmed success".into();
        }
        Ok((StatusCode::OK, body)) => serde_json::from_slice::<super::App>(&body),
        _ => {
            return "could not determine whether deletion started; check app show or status".into();
        }
    };
    let Ok(app) = app else {
        return "could not decode deletion state; check app show or status".into();
    };
    if !app.deleting {
        return "App is not marked deleting; inspect it before retrying".into();
    }
    let mut state = "App deletion is pending; cleanup may continue in organismd".to_string();
    if let Some(error) = app.cleanup_error {
        state.push_str(&format!("; cleanup failed: {error}"));
    }
    if let Some(remaining) = app.cleanup_retry_remaining_ms {
        state.push_str(&format!("; {}", super::retry_in(remaining)));
    }
    state
}

pub(super) fn app_path(name: &str) -> String {
    format!("/apps/{}", utf8_percent_encode(name, NON_ALPHANUMERIC))
}

pub(super) async fn request(
    socket: &Path,
    timeout: Duration,
    method: Method,
    path: &str,
    body: Option<Value>,
) -> anyhow::Result<Bytes> {
    super::success(raw_request(socket, timeout, method, path, body).await?)
}

async fn raw_request(
    socket: &Path,
    timeout: Duration,
    method: Method,
    path: &str,
    body: Option<Value>,
) -> anyhow::Result<(StatusCode, Bytes)> {
    tokio::time::timeout(timeout, async {
        crate::http::request(
            super::connect(socket).await?,
            method.clone(),
            "organismd",
            path,
            body.map(|body| body.to_string().into()),
        )
        .await
    })
    .await
    .with_context(|| {
        format!(
            "{method} {path} timed out after {} seconds",
            timeout.as_secs()
        )
    })?
}
