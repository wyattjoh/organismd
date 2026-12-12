//! organismd's HTTP/JSON API.

mod state;
mod tokens;

use std::collections::BTreeMap;
use std::convert::Infallible;
use std::os::unix::process::ExitStatusExt as _;
use std::sync::Arc;

use axum::body::Body;
use axum::extract::rejection::JsonRejection;
use axum::extract::{DefaultBodyLimit, FromRequest, MatchedPath, Path, Query, Request, State};
use axum::http::{HeaderMap, HeaderValue, StatusCode, Uri, header};
use axum::middleware::{self, Next};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post, put};
use axum::{Extension, Json, Router};
use base64::Engine as _;
use base64::engine::general_purpose::STANDARD as BASE64;
use bytes::Bytes;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use tokio::io::{AsyncRead, AsyncReadExt as _};
use tokio::process::Child;
use tokio::sync::{mpsc, watch};

use crate::access::{self, ApiTokens, Principal, Scope};
use crate::app::{NewApp, Patch, Retired};
use crate::artifact::Artifact;
use crate::registry::Deployed;
use crate::state::Stacks;
use crate::supervisor::{self, Operator, Supervisor};
use state::Leased;

/// Flips to `true` once organismd starts stopping, so a running operator
/// command is killed instead of holding the shutdown open.
#[derive(Clone)]
pub struct Stopping(pub watch::Receiver<bool>);

/// The largest Artifact the API accepts, wasm included.
const MAX_ARTIFACT_BYTES: usize = 64 * 1024 * 1024;

/// The largest asset body the API accepts, celld's limit for one asset.
const MAX_ASSET_BYTES: usize = crate::artifact::assets::MAX_FILE_BYTES as usize;

/// The API, every route behind [`authorize`]. Serve it through [`local`] or
/// [`remote`], which say who sent each request.
pub fn router(supervisor: Arc<Supervisor>, stacks: Arc<Stacks>, tokens: Arc<ApiTokens>) -> Router {
    let operator_limit = supervisor.operator_max_body_bytes();
    Router::new()
        .route("/status", get(status))
        .route("/events", get(events))
        .route("/apps", axum::routing::post(create_app))
        .route(
            "/apps/{name}",
            get(get_app).patch(update_app).delete(delete_app),
        )
        .route("/apps/{name}/commit", post(commit))
        .route("/apps/{name}/config", get(app_config))
        .route("/apps/{name}/workers", get(app_workers))
        .route("/apps/{name}/logs", get(app_logs))
        .route("/apps/{name}/celld", post(run_celld))
        .route(
            "/apps/{name}/d1/{database}/query",
            post(d1_query).layer(DefaultBodyLimit::max(operator_limit)),
        )
        .route("/apps/{name}/d1/{database}/migrations", get(d1_migrations))
        .route(
            "/apps/{name}/storage-credentials/rotate",
            post(rotate_storage_credentials),
        )
        .route(
            "/artifacts",
            post(stage).layer(DefaultBodyLimit::max(MAX_ARTIFACT_BYTES)),
        )
        .route(
            "/artifacts/assets/{sha256}",
            put(stage_asset).layer(DefaultBodyLimit::max(MAX_ASSET_BYTES)),
        )
        .route("/artifacts/assets/missing", post(missing_assets))
        .layer(Extension(stacks.clone()))
        .with_state(supervisor)
        .merge(state::router(stacks))
        .merge(tokens::router(tokens))
        .layer(middleware::from_fn(authorize))
}

/// The API as the Unix socket serves it: every request is an admin's, since
/// filesystem permissions guard the socket.
pub fn local(router: Router) -> Router {
    router.layer(Extension(Principal::Admin))
}

/// The API as the TCP listener serves it: every request needs an API token,
/// or the break-glass admin token, as its bearer token.
pub fn remote(router: Router, tokens: Arc<ApiTokens>) -> Router {
    router.layer(middleware::from_fn_with_state(tokens, authenticate))
}

/// Resolves the bearer token to the principal it authenticates as, or
/// refuses the request with a 401.
async fn authenticate(
    State(tokens): State<Arc<ApiTokens>>,
    mut request: Request,
    next: Next,
) -> Response {
    let Some(principal) = bearer(request.headers()).and_then(|bearer| tokens.authenticate(bearer))
    else {
        return unauthorized("a valid bearer token is required");
    };
    request.extensions_mut().insert(principal);
    next.run(request).await
}

/// Refuses, with a 403, a principal the route's entry in
/// [`access::ROUTES`] doesn't let through; a route without one is an
/// admin's alone. The route checks a deploy token's Scope itself.
async fn authorize(request: Request, next: Next) -> Response {
    let Some(principal) = request.extensions().get::<Principal>() else {
        return unauthorized("a valid bearer token is required");
    };
    let matched = request.extensions().get::<MatchedPath>();
    let method = request.method().as_str();
    if let Err(refused) = access::authorize(principal, method, matched.map(MatchedPath::as_str)) {
        return refused.into_response();
    }
    next.run(request).await
}

/// The bearer token `headers` present, if any.
fn bearer(headers: &HeaderMap) -> Option<&str> {
    headers
        .get(header::AUTHORIZATION)
        .and_then(|value| value.to_str().ok())
        .and_then(|value| value.strip_prefix("Bearer "))
}

/// The 401 that asks for a bearer token.
fn unauthorized(message: &str) -> Response {
    let mut response = error(StatusCode::UNAUTHORIZED, message.to_string());
    response
        .headers_mut()
        .insert(header::WWW_AUTHENTICATE, HeaderValue::from_static("Bearer"));
    response
}

/// A JSON request body. One that doesn't read as `T` is refused with a 400
/// saying why.
struct JsonBody<T>(T);

impl<T, S> FromRequest<S> for JsonBody<T>
where
    Json<T>: FromRequest<S, Rejection = JsonRejection>,
    S: Send + Sync,
{
    type Rejection = Response;

    async fn from_request(request: Request, state: &S) -> Result<Self, Self::Rejection> {
        match Json::<T>::from_request(request, state).await {
            Ok(Json(body)) => Ok(Self(body)),
            Err(rejection) => Err(error(StatusCode::BAD_REQUEST, rejection.body_text())),
        }
    }
}

async fn d1_query(
    State(supervisor): State<Arc<Supervisor>>,
    Extension(principal): Extension<Principal>,
    Path((name, database)): Path<(String, String)>,
    request: Request,
) -> Response {
    let session = match supervisor.d1_session(&name, scope_of(&principal)) {
        Ok(session) => session,
        Err(refused) => return refused.into_response(),
    };
    let body = match tokio::time::timeout(
        std::time::Duration::from_secs(30),
        axum::body::Bytes::from_request(request, &supervisor),
    )
    .await
    {
        Ok(Ok(body)) => body,
        Ok(Err(refused)) => return refused.into_response(),
        Err(_) => {
            return error(
                StatusCode::REQUEST_TIMEOUT,
                "timed out reading D1 request".into(),
            );
        }
    };
    session
        .request(database, Some(body))
        .await
        .map(Json)
        .into_response()
}

async fn d1_migrations(
    State(supervisor): State<Arc<Supervisor>>,
    Extension(principal): Extension<Principal>,
    Path((name, database)): Path<(String, String)>,
) -> Result<Json<serde_json::Value>, supervisor::d1::D1Error> {
    let session = supervisor.d1_session(&name, scope_of(&principal))?;
    session.request(database, None).await.map(Json)
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct OperatorCommand {
    args: Vec<String>,
}

/// One line of an operator command's NDJSON response. Output is base64 so
/// binary values (`kv get`, `r2 get`) survive; `exit` is always last.
#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
enum Frame {
    Stdout(String),
    Stderr(String),
    Exit(i32),
}

impl Frame {
    fn line(&self) -> Bytes {
        let mut line = serde_json::to_vec(self).expect("a frame serializes");
        line.push(b'\n');
        line.into()
    }
}

/// Runs `celld <args>` against the App's Fleet and streams its stdout,
/// stderr and exit code back as they happen.
async fn run_celld(
    State(supervisor): State<Arc<Supervisor>>,
    Extension(Stopping(stopping)): Extension<Stopping>,
    Extension(principal): Extension<Principal>,
    Path(name): Path<String>,
    JsonBody(command): JsonBody<OperatorCommand>,
) -> Response {
    let operator = match supervisor.operator(&name, &command.args, scope_of(&principal)) {
        Ok(operator) => operator,
        Err(failure) => return failure.into_response(),
    };
    let (frames, body) = mpsc::channel(16);
    tokio::spawn(stream_output(operator, frames, stopping));
    let body = futures::stream::unfold(body, |mut body| async move {
        let frame = body.recv().await?;
        Some((Ok::<_, Infallible>(frame), body))
    });
    (
        [(header::CONTENT_TYPE, "application/x-ndjson")],
        Body::from_stream(body),
    )
        .into_response()
}

/// Streams the command's output and exit code into `frames`. The command is
/// killed, and reaped, when the client goes away, its App is deleted, or
/// organismd stops, including while a frame waits on a client that isn't
/// reading.
async fn stream_output(
    operator: Operator,
    frames: mpsc::Sender<Bytes>,
    mut stopping: watch::Receiver<bool>,
) {
    let Operator {
        mut child,
        mut cancelled,
    } = operator;
    let stdout = child.stdout.take().expect("stdout is piped");
    let stderr = child.stderr.take().expect("stderr is piped");
    let finished = tokio::select! {
        finished = pump(stdout, stderr, &frames) => finished,
        _ = frames.closed() => false,
        _ = cancelled.wait_for(|cancelled| *cancelled) => false,
        _ = stopping.wait_for(|stopping| *stopping) => false,
    };
    if !finished {
        kill_group(&child);
    }
    let code = match child.wait().await {
        Ok(status) => status
            .code()
            .or_else(|| status.signal().map(|signal| 128 + signal))
            .unwrap_or(1),
        Err(_) => 1,
    };
    // The command is reaped, so a waiting delete may go on now, whatever
    // happens to the exit frame.
    drop(cancelled);
    tokio::select! {
        _ = frames.send(Frame::Exit(code).line()) => {}
        _ = frames.closed() => {}
        _ = stopping.wait_for(|stopping| *stopping) => {}
    }
}

/// Copies stdout and stderr into `frames` until both close. Returns `false`
/// if the client went away first.
async fn pump(
    mut stdout: impl AsyncRead + Unpin,
    mut stderr: impl AsyncRead + Unpin,
    frames: &mpsc::Sender<Bytes>,
) -> bool {
    let (mut out, mut err) = (vec![0; 8192], vec![0; 8192]);
    let (mut out_open, mut err_open) = (true, true);
    while out_open || err_open {
        let frame = tokio::select! {
            read = stdout.read(&mut out), if out_open => match read {
                Ok(0) | Err(_) => { out_open = false; None }
                Ok(n) => Some(Frame::Stdout(BASE64.encode(&out[..n]))),
            },
            read = stderr.read(&mut err), if err_open => match read {
                Ok(0) | Err(_) => { err_open = false; None }
                Ok(n) => Some(Frame::Stderr(BASE64.encode(&err[..n]))),
            },
        };
        let Some(frame) = frame else { continue };
        if frames.send(frame.line()).await.is_err() {
            return false;
        }
    }
    true
}

/// Kills the command and anything it started; it leads its own group.
fn kill_group(child: &Child) {
    if let Some(pid) = child.id() {
        // SAFETY: kill has no memory-safety preconditions.
        unsafe {
            libc::kill(-(pid as libc::pid_t), libc::SIGKILL);
        }
    }
}

/// An authenticated, latest-value NDJSON feed. Each connection starts with
/// a snapshot; reconnects need no cursor. Shutdown ends even idle streams.
async fn events(
    State(supervisor): State<Arc<Supervisor>>,
    Extension(Stopping(stopping)): Extension<Stopping>,
) -> Response {
    let receiver = supervisor.subscribe_events();
    let body = futures::stream::unfold(receiver, move |mut receiver| {
        let mut stopping = stopping.clone();
        async move {
            if *stopping.borrow() {
                return None;
            }
            // Wait for a publication after subscribing, rather than
            // returning the sampler's possibly stale idle snapshot.
            tokio::select! {
                changed = receiver.changed() => if changed.is_err() { return None; },
                _ = stopping.wait_for(|stopping| *stopping) => return None,
            }
            let line = receiver.borrow_and_update().clone()?;
            Some((
                Ok::<_, Infallible>(Bytes::copy_from_slice(line.as_bytes())),
                receiver,
            ))
        }
    });
    (
        [
            (header::CONTENT_TYPE, "application/x-ndjson"),
            (header::CACHE_CONTROL, "no-store"),
        ],
        Body::from_stream(body),
    )
        .into_response()
}

/// `GET /apps/{name}/logs`'s query: `worker` narrows the lines to that
/// script's and the Node's, and `tail` the backlog to its last lines.
#[derive(Deserialize)]
struct LogsQuery {
    worker: Option<String>,
    tail: Option<usize>,
}

/// An App's recent Node output as NDJSON, one [`crate::log::Line`] per
/// line: the buffered backlog, then each new line as its Node prints it,
/// until the App is deleted, organismd stops or the client goes away. A
/// reader too slow for the live lines skips the ones it missed. With
/// `?worker=<script>`, only that Worker's lines and the Node's, which no
/// Worker printed (404 when the App has no such Worker); with `?tail=<n>`,
/// only the last `n` lines of the backlog.
async fn app_logs(
    State(supervisor): State<Arc<Supervisor>>,
    Extension(Stopping(stopping)): Extension<Stopping>,
    Extension(principal): Extension<Principal>,
    Path(name): Path<String>,
    uri: Uri,
) -> Response {
    // Every principal meets the App's Scope check before its query is read,
    // so a refused one learns nothing from a malformed or unknown query.
    let logs = match supervisor.logs_for(&name, scope_of(&principal)) {
        Ok(logs) => logs,
        Err(failure) => return failure.into_response(),
    };
    let Query(LogsQuery { worker, tail }) = match Query::try_from_uri(&uri) {
        Ok(query) => query,
        Err(rejection) => {
            let why = format!("query: {}", rejection.body_text());
            return supervisor::Error::Invalid(why).into_response();
        }
    };
    if let Some(worker) = worker.as_deref()
        && !logs.knows(worker)
    {
        let why = format!("App {name} has no Worker {worker}");
        return supervisor::Error::NotFound(why).into_response();
    }
    let (backlog, live) = logs.follow();
    let line = |line: &crate::log::Line| {
        let mut bytes = serde_json::to_vec(line).expect("a log line serializes");
        bytes.push(b'\n');
        Ok::<_, Infallible>(Bytes::from(bytes))
    };
    let shown = move |kept: &crate::log::Line| kept.shown_for(worker.as_deref());
    let mut backlog = (backlog.iter().filter(|kept| shown(kept)))
        .map(|kept| line(kept))
        .collect::<Vec<_>>();
    if let Some(tail) = tail {
        backlog.drain(..backlog.len().saturating_sub(tail));
    }
    let backlog = futures::stream::iter(backlog);
    let live = futures::stream::unfold((live, logs), move |(mut live, logs)| {
        let mut stopping = stopping.clone();
        let shown = shown.clone();
        async move {
            loop {
                if *stopping.borrow() {
                    return None;
                }
                let next = tokio::select! {
                    next = live.recv() => next,
                    _ = logs.closed() => return None,
                    _ = stopping.wait_for(|stopping| *stopping) => return None,
                };
                match next {
                    Ok(next) if shown(&next) => return Some((line(&next), (live, logs))),
                    Ok(_) => continue,
                    Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => continue,
                    Err(tokio::sync::broadcast::error::RecvError::Closed) => return None,
                }
            }
        }
    });
    (
        [
            (header::CONTENT_TYPE, "application/x-ndjson"),
            (header::CACHE_CONTROL, "no-store"),
        ],
        Body::from_stream(futures::StreamExt::chain(backlog, live)),
    )
        .into_response()
}

async fn status(
    State(supervisor): State<Arc<Supervisor>>,
    Extension(principal): Extension<Principal>,
) -> Response {
    let status = supervisor.status().await;
    let Some(scope) = principal.scope() else {
        return Json(status).into_response();
    };
    match serde_json::to_value(status) {
        Ok(status) => Json(scoped_status(status, scope)).into_response(),
        Err(failure) => error(StatusCode::INTERNAL_SERVER_ERROR, failure.to_string()),
    }
}

/// What a deploy token sees of the Organism's status: the Organism-wide
/// facts a deploy needs, and the Apps of its Scope alone.
fn scoped_status(status: Value, scope: &Scope) -> Value {
    let pick = |section: &Value, fields: &[&str]| -> Value {
        (fields.iter())
            .filter_map(|field| Some((field.to_string(), section.get(*field)?.clone())))
            .collect::<serde_json::Map<_, _>>()
            .into()
    };
    let in_scope = |app: &&Value| {
        serde_json::from_value::<crate::app::ManagedBy>(app["managedBy"].clone())
            .is_ok_and(|managed_by| scope.covers(&managed_by))
    };
    let apps: Vec<Value> = (status["apps"].as_array().into_iter().flatten())
        .filter(in_scope)
        .cloned()
        .collect();
    json!({
        "id": status["id"],
        "workerAccessVersion": status["workerAccessVersion"],
        "apps": apps,
        "tailscale": pick(&status["tailscale"], &["enabled", "magicDnsSuffix"]),
        "public": pick(&status["public"], &["enabled", "domains"]),
        "sandbox": pick(&status["sandbox"], &["mode"]),
        "storageCredentials": pick(&status["storageCredentials"], &["mode"]),
    })
}

async fn create_app(
    State(supervisor): State<Arc<Supervisor>>,
    Extension(principal): Extension<Principal>,
    Leased(claim): Leased,
    JsonBody(app): JsonBody<NewApp>,
) -> Response {
    let app = match app.into_app() {
        Ok(app) => app,
        Err(refused) => return supervisor::Error::Invalid(refused).into_response(),
    };
    if let Some(scope) = principal.scope()
        && !scope.takes_name(&app.name)
    {
        return supervisor::Error::Forbidden(format!(
            "the deploy token's Scope ({}) does not let a create take the name {}",
            scope.describe(),
            app.name
        ))
        .into_response();
    }
    match supervisor.create(app, claim).await {
        Ok(view) => (StatusCode::CREATED, Json(view)).into_response(),
        Err(failure) => failure.into_response(),
    }
}

async fn get_app(
    State(supervisor): State<Arc<Supervisor>>,
    Extension(principal): Extension<Principal>,
    Path(name): Path<String>,
) -> Response {
    respond(supervisor.get_for(&name, scope_of(&principal)))
}

/// The Scope a deploy token's requests are confined to, if any.
pub(super) fn scope_of(principal: &Principal) -> Option<&Scope> {
    principal.scope().map(|scope| &**scope)
}

async fn app_config(
    State(supervisor): State<Arc<Supervisor>>,
    Extension(principal): Extension<Principal>,
    Path(name): Path<String>,
) -> Response {
    let committed = supervisor
        .committed_config(&name, scope_of(&principal))
        .await;
    respond(committed.map(|committed| {
        json!({
            "app": name,
            "version": committed.version,
            "artifact": committed.artifact,
            "config": committed.config,
        })
    }))
}

/// Every Worker of the App's last Commit, in deploy order, with its role,
/// the script it deployed under, its Artifact and that Artifact's config as
/// stored.
async fn app_workers(
    State(supervisor): State<Arc<Supervisor>>,
    Extension(principal): Extension<Principal>,
    Path(name): Path<String>,
) -> Response {
    let committed = supervisor
        .committed_workers(&name, scope_of(&principal))
        .await;
    respond(committed.map(|committed| {
        AppWorkers {
            app: name,
            version: committed.version,
            workers: (committed.workers.into_iter())
                .map(|(view, config)| CommittedWorker { view, config })
                .collect(),
        }
    }))
}

/// `GET /apps/{name}/workers`'s body.
#[derive(Serialize)]
struct AppWorkers {
    app: String,
    version: Option<String>,
    workers: Vec<CommittedWorker>,
}

/// One Worker of [`AppWorkers`]: its view and its Artifact's config.
#[derive(Serialize)]
struct CommittedWorker {
    #[serde(flatten)]
    view: supervisor::WorkerView,
    config: serde_json::Map<String, Value>,
}

async fn update_app(
    State(supervisor): State<Arc<Supervisor>>,
    Path(name): Path<String>,
    Leased(claim): Leased,
    JsonBody(patch): JsonBody<Patch>,
) -> Response {
    if let Err(refused) = patch.refused() {
        return supervisor::Error::Invalid(refused).into_response();
    }
    respond(supervisor.update(&name, patch, claim).await)
}

async fn rotate_storage_credentials(
    State(supervisor): State<Arc<Supervisor>>,
    Path(name): Path<String>,
    Leased(claim): Leased,
) -> Response {
    respond(supervisor.rotate_storage_credentials(&name, claim).await)
}

async fn delete_app(
    State(supervisor): State<Arc<Supervisor>>,
    Path(name): Path<String>,
    Leased(claim): Leased,
) -> Response {
    no_content(supervisor.delete(&name, claim).await)
}

async fn stage(
    State(supervisor): State<Arc<Supervisor>>,
    Leased(claim): Leased,
    body: Result<Json<Artifact>, JsonRejection>,
) -> Response {
    let Json(artifact) = match body {
        Ok(body) => body,
        Err(rejection) => {
            let status = match rejection.status() {
                StatusCode::PAYLOAD_TOO_LARGE => StatusCode::PAYLOAD_TOO_LARGE,
                _ => StatusCode::BAD_REQUEST,
            };
            return error(status, rejection.body_text());
        }
    };
    match supervisor.stage(artifact, claim).await {
        Ok(id) => (StatusCode::CREATED, Json(json!({ "id": id }))).into_response(),
        Err(failure) => failure.into_response(),
    }
}

async fn stage_asset(
    State(supervisor): State<Arc<Supervisor>>,
    Path(digest): Path<String>,
    Leased(claim): Leased,
    body: Result<Bytes, axum::extract::rejection::BytesRejection>,
) -> Response {
    let body = match body {
        Ok(body) => body,
        Err(rejection) => return error(rejection.status(), rejection.body_text()),
    };
    no_content(supervisor.stage_asset(&digest, body, claim).await)
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct MissingAssets {
    digests: Vec<String>,
}

async fn missing_assets(
    State(supervisor): State<Arc<Supervisor>>,
    JsonBody(request): JsonBody<MissingAssets>,
) -> Response {
    let missing = supervisor.missing_assets(request.digests).await;
    respond(missing.map(|missing| json!({ "missing": missing })))
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct CommitRequest {
    /// The Workers to deploy, each with its own `artifact`, `script`,
    /// optional `service` and `public` routes, and optional compiled `access`.
    /// A workerd App generates its own internal router, never a Worker entry.
    #[serde(default)]
    workers: Option<Vec<supervisor::CommitWorker>>,
    /// The script of the Worker that serves the Hosts naming no Worker.
    #[serde(default)]
    default_script: Option<String>,
    /// Worker vars this Commit adds to the Artifact's own.
    #[serde(default)]
    vars: BTreeMap<String, String>,
    /// Native App secrets by Worker script and binding name. Never enter Deployed.
    #[serde(default)]
    secrets: crate::secrets::commit_sets::SecretBindings,
    /// The shape from before per-Worker exposure, refused by name.
    #[serde(default)]
    artifacts: Retired,
}

impl CommitRequest {
    /// The Commit it asks for.
    fn into_commit(
        self,
    ) -> Result<(Deployed, crate::secrets::commit_sets::SecretBindings), supervisor::Error> {
        let refused = |why: &str| Err(supervisor::Error::Invalid(why.to_string()));
        if self.artifacts.present() {
            return refused(
                "artifacts: a Commit names its Workers in `workers`, each deployed under its own script with its own `service` and `public`, and the `defaultScript` serving the Hosts naming no Worker",
            );
        }
        let Some(workers) = self.workers else {
            return refused("workers: a Commit names the Workers it deploys");
        };
        if self.default_script.is_none() {
            return refused(
                "defaultScript: a Commit names the script serving the Hosts naming no Worker",
            );
        }
        Ok((
            Deployed {
                workers,
                vars: self.vars,
                secrets: None,
                default_script: self.default_script,
            },
            self.secrets,
        ))
    }
}

async fn commit(
    State(supervisor): State<Arc<Supervisor>>,
    Path(name): Path<String>,
    Leased(claim): Leased,
    request: Result<Json<CommitRequest>, JsonRejection>,
) -> Response {
    let request = match request {
        Ok(Json(request)) => request,
        Err(rejection) => {
            // Serde data errors may contain the offending value, including secrets.
            let status = match rejection {
                JsonRejection::JsonDataError(_) => StatusCode::BAD_REQUEST,
                _ => rejection.status(),
            };
            return error(status, "invalid Commit request body".into());
        }
    };
    let (commit, secrets) = match request.into_commit() {
        Ok(commit) => commit,
        Err(refused) => return refused.into_response(),
    };
    // A disconnected caller must not abandon a live candidate or Registry CAS.
    let app_name = name.clone();
    let committed =
        tokio::spawn(async move { supervisor.commit(&app_name, commit, secrets, claim).await })
            .await
            .unwrap_or_else(|error| {
                Err(supervisor::Error::Internal(anyhow::anyhow!(
                    "the Commit failed: {error}"
                )))
            });
    respond(committed.map(|committed| {
        json!({
            "app": name,
            "artifact": committed.artifact,
            "version": committed.version,
        })
    }))
}

impl IntoResponse for supervisor::d1::D1Error {
    fn into_response(self) -> Response {
        match self {
            Self::Failure(error) => error.into_response(),
            Self::Unavailable(message) => error(StatusCode::SERVICE_UNAVAILABLE, message),
        }
    }
}

impl IntoResponse for supervisor::Error {
    fn into_response(self) -> Response {
        match self {
            Self::Invalid(message) => error(StatusCode::BAD_REQUEST, message),
            Self::Forbidden(message) => error(StatusCode::FORBIDDEN, message),
            Self::NotFound(message) => error(StatusCode::NOT_FOUND, message),
            Self::Conflict(message) => error(StatusCode::CONFLICT, message),
            Self::Internal(failure) => {
                error(StatusCode::INTERNAL_SERVER_ERROR, format!("{failure:#}"))
            }
        }
    }
}

/// A JSON body for a success, the failure's response otherwise.
fn respond<T: Serialize>(result: Result<T, supervisor::Error>) -> Response {
    match result {
        Ok(body) => Json(body).into_response(),
        Err(failure) => failure.into_response(),
    }
}

/// A 204 for a success, the failure's response otherwise.
fn no_content(result: Result<(), supervisor::Error>) -> Response {
    match result {
        Ok(()) => StatusCode::NO_CONTENT.into_response(),
        Err(failure) => failure.into_response(),
    }
}

fn error(status: StatusCode, message: String) -> Response {
    (status, Json(json!({ "error": message }))).into_response()
}
