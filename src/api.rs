//! organismd's HTTP/JSON API.

mod body;
mod objects;
mod operator;
mod reads;
mod stage;
mod state;
mod tokens;

use std::collections::BTreeMap;
use std::convert::Infallible;
use std::sync::Arc;

use axum::body::Body;
use axum::extract::rejection::JsonRejection;
use axum::extract::{DefaultBodyLimit, FromRequest, MatchedPath, Path, Query, Request, State};
use axum::http::{HeaderMap, HeaderValue, StatusCode, Uri, header};
use axum::middleware::{self, Next};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post, put};
use axum::{Extension, Json, Router};
use bytes::Bytes;
use futures::{Stream, StreamExt as _};
use serde::{Deserialize, Serialize};
use serde_json::value::RawValue;
use serde_json::{Value, json};
use tokio::sync::watch;

use crate::access::{self, ApiTokens, Principal, Scope, Validity};
use crate::app::{NewApp, Patch, Retired};
use crate::artifact::{self, Artifact};
use crate::registry::Deployed;
use crate::state::Stacks;
use crate::supervisor::{self, Supervisor};
use crate::token::sha256_hex;
use operator::{Route, forward};
use state::Leased;

/// Flips to `true` once organismd starts stopping, ending live feeds.
#[derive(Clone)]
pub struct Stopping(pub watch::Receiver<bool>);

/// The largest Artifact the API accepts, wasm included.
const MAX_ARTIFACT_BYTES: usize = 64 * 1024 * 1024;

/// The largest asset body the API accepts, organismd's limit for one asset.
const MAX_ASSET_BYTES: usize = crate::artifact::assets::MAX_FILE_BYTES as usize;

/// The API, every route behind [`authorize`]. Serve it through [`local`] or
/// [`remote`], which say who sent each request.
pub fn router(supervisor: Arc<Supervisor>, stacks: Arc<Stacks>, tokens: Arc<ApiTokens>) -> Router {
    let operator_limit = supervisor.operator_max_body_bytes();
    Router::new()
        .route("/status", get(status))
        .route("/tailnet/policy", get(tailnet_policy))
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
        .route("/apps/{name}/deploys", get(app_deploys))
        .route("/apps/{name}/metrics", get(app_metrics))
        .route(
            "/apps/{name}/kv/{namespace}/keys/{key}",
            get(forward)
                .put(forward)
                .delete(forward)
                .layer(Extension(Route::KvKey)),
        )
        .route(
            "/apps/{name}/kv/{namespace}/list",
            get(forward).layer(Extension(Route::KvList)),
        )
        .route(
            "/apps/{name}/kv/{namespace}/bulk/get",
            post(forward).layer(Extension(Route::KvBulkGet)),
        )
        .route(
            "/apps/{name}/kv/{namespace}/bulk/put",
            post(forward).layer(Extension(Route::KvBulkPut)),
        )
        .route(
            "/apps/{name}/kv/{namespace}/bulk/delete",
            post(forward).layer(Extension(Route::KvBulkDelete)),
        )
        .route(
            "/apps/{name}/r2/{bucket}/objects/{key}",
            get(forward)
                .head(forward)
                .put(forward)
                .delete(forward)
                .layer(Extension(Route::R2Object)),
        )
        .route(
            "/apps/{name}/r2/{bucket}/list",
            get(forward).layer(Extension(Route::R2List)),
        )
        .route(
            "/apps/{name}/r2/{bucket}/multi-delete",
            post(forward).layer(Extension(Route::R2MultiDelete)),
        )
        .route(
            "/apps/{name}/d1/{database}/query",
            post(d1_query).layer(DefaultBodyLimit::max(operator_limit)),
        )
        .route("/apps/{name}/d1/{database}/migrations", get(d1_migrations))
        .route(
            "/apps/{name}/durable-objects/{class}/export",
            post(objects::export),
        )
        .route(
            "/apps/{name}/durable-objects/discard",
            post(objects::discard),
        )
        .route(
            "/apps/{name}/durable-objects/{class}/import",
            post(objects::import).layer(Extension(stage::Uploads::default())),
        )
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
        .layer(Extension(reads::Reads::default()))
        .with_state(supervisor)
        .merge(state::router(stacks.clone()))
        .merge(tokens::router(tokens, stacks))
        .layer(middleware::from_fn(authorize))
}

/// The API as the Unix socket serves it: every request is an admin's, since
/// filesystem permissions guard the socket.
pub fn local(router: Router) -> Router {
    router
        .layer(Extension(Principal::Admin))
        .layer(Extension(Validity::default()))
        .layer(Extension(reads::Caller::default()))
        .layer(middleware::from_fn(linger))
}

/// Takes the rest of an upload that was answered early ([`body::linger`]).
async fn linger(request: Request, next: Next) -> Response {
    next.run(body::linger(request)).await
}

/// The API as the TCP listener serves it: every request needs an API token,
/// or the break-glass admin token, as its bearer token.
pub fn remote(router: Router, tokens: Arc<ApiTokens>) -> Router {
    router.layer(middleware::from_fn_with_state(tokens, authenticate))
}

/// Resolves the bearer token to the principal it authenticates as and how
/// long that lasts, or refuses the request with a 401. A request whose
/// token ends, or whose body stops arriving, before its body is read is
/// refused then ([`body::guard`]).
async fn authenticate(
    State(tokens): State<Arc<ApiTokens>>,
    request: Request,
    next: Next,
) -> Response {
    let mut request = body::linger(request);
    let Some((principal, validity)) =
        bearer(request.headers()).and_then(|bearer| tokens.authenticate(bearer))
    else {
        return unauthorized("a valid bearer token is required");
    };
    request.extensions_mut().insert(principal);
    let caller =
        bearer(request.headers()).map_or_else(String::new, |token| sha256_hex(token.as_bytes()));
    request.extensions_mut().insert(reads::Caller(caller));
    request.extensions_mut().insert(validity.clone());
    let (request, body) = body::guard(request, validity);
    body.explain(next.run(request).await)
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
    let session = match supervisor.operator_session(&name, scope_of(&principal)) {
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
        .d1_request(database, Some(body))
        .await
        .map(raw_json)
        .into_response()
}

async fn d1_migrations(
    State(supervisor): State<Arc<Supervisor>>,
    Extension(principal): Extension<Principal>,
    Path((name, database)): Path<(String, String)>,
) -> Result<Response, supervisor::operator::OperatorError> {
    let session = supervisor.operator_session(&name, scope_of(&principal))?;
    session.d1_request(database, None).await.map(raw_json)
}

/// A 200 whose body is `json` as it stands.
fn raw_json(json: Bytes) -> Response {
    ([(header::CONTENT_TYPE, "application/json")], json).into_response()
}

/// A streamed NDJSON answer that ends once the access of the request it
/// answers does, even with lines still to send.
fn ndjson(
    lines: impl Stream<Item = Result<Bytes, Infallible>> + Send + 'static,
    validity: Validity,
) -> Response {
    let ended = async move {
        let id = validity.ended().await;
        eprintln!("organismd: API token {id} was revoked or expired; ended its open stream");
    };
    (
        [
            (header::CONTENT_TYPE, "application/x-ndjson"),
            (header::CACHE_CONTROL, "no-store"),
        ],
        Body::from_stream(lines.take_until(ended)),
    )
        .into_response()
}

/// An authenticated, latest-value NDJSON feed. Each connection starts with
/// a snapshot; reconnects need no cursor. Shutdown ends even idle streams,
/// as does the end of the request's API token.
async fn events(
    State(supervisor): State<Arc<Supervisor>>,
    Extension(Stopping(stopping)): Extension<Stopping>,
    Extension(validity): Extension<Validity>,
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
    ndjson(body, validity)
}

/// `GET /apps/{name}/logs`'s query: `worker` narrows the lines to that
/// script's and the Instance's, and `tail` the backlog to its last lines.
#[derive(Deserialize)]
struct LogsQuery {
    worker: Option<String>,
    tail: Option<usize>,
}

/// An App's recent Instance output as NDJSON, one [`crate::log::Line`] per
/// line: the buffered backlog, then each new line as its Instance prints it,
/// until the App is deleted, organismd stops, the request's API token is
/// revoked or expires, or the client goes away. A reader too slow for the
/// live lines skips the ones it missed. With `?worker=<script>`, only that
/// Worker's lines and the Instance's, which no Worker printed (404 when the
/// App has no such Worker); with `?tail=<n>`, only the last `n` lines of the
/// backlog.
async fn app_logs(
    State(supervisor): State<Arc<Supervisor>>,
    Extension(Stopping(stopping)): Extension<Stopping>,
    Extension(principal): Extension<Principal>,
    Extension(validity): Extension<Validity>,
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
    ndjson(backlog.chain(live), validity)
}

async fn tailnet_policy(State(supervisor): State<Arc<Supervisor>>) -> Response {
    match supervisor.tailnet_policy() {
        Ok(policy) => policy.into_response(),
        Err(refused) => refused.into_response(),
    }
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
        "workerdCommitVersion": status["workerdCommitVersion"],
        "workerdWorkflowAliases": status["workerdWorkflowAliases"],
        "workerdDurableObjectMoves": status["workerdDurableObjectMoves"],
        "workerdCommitSettings": status["workerdCommitSettings"],
        "workerdRecordRequests": status["workerdRecordRequests"],
        "workerdProtect": status["workerdProtect"],
        "workerdStorageWarning": status["workerdStorageWarning"],
        "workerdCommitSource": status["workerdCommitSource"],
        "workerdCommitOutbound": status["workerdCommitOutbound"],
        "apps": apps,
        "tailscale": pick(&status["tailscale"], &["enabled", "magicDnsSuffix", "appMachines"]),
        "public": pick(&status["public"], &["enabled", "domains"]),
        "sandbox": pick(&status["sandbox"], &["mode"]),
        "storageCredentials": pick(&status["storageCredentials"], &["mode"]),
    })
}

async fn create_app(
    State(supervisor): State<Arc<Supervisor>>,
    Extension(principal): Extension<Principal>,
    Leased(authority): Leased,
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
    match supervisor.create(app, authority).await {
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
            owner: committed.owner,
            managed_by: committed.managed_by,
            durable_object_classes: committed.durable_object_classes,
            workers: (committed.workers.into_iter())
                .map(|(view, config)| CommittedWorker { view, config })
                .collect(),
        }
    }))
}

/// The App's deploy history, newest first.
async fn app_deploys(
    State(supervisor): State<Arc<Supervisor>>,
    Extension(principal): Extension<Principal>,
    Path(name): Path<String>,
) -> Response {
    let deploys = supervisor.deploys(&name, scope_of(&principal)).await;
    respond(deploys.map(|deploys| serde_json::json!({ "app": name, "deploys": deploys })))
}

/// `GET /apps/{name}/metrics`'s query.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct MetricsQuery {
    range: Option<String>,
    worker: Option<String>,
}

/// The App's request metrics over `?range=`, `24h` unless it says otherwise,
/// of `?worker=<script>` alone when one is named (404 when the App has no such
/// Worker). A few are answered at a time ([`reads::Reads`]).
async fn app_metrics(
    State(supervisor): State<Arc<Supervisor>>,
    Extension(principal): Extension<Principal>,
    Extension(reads): Extension<reads::Reads>,
    Extension(caller): Extension<reads::Caller>,
    Path(name): Path<String>,
    uri: Uri,
) -> Response {
    // The Scope check comes before the query is read, as for the logs.
    let metrics = match supervisor.metrics_for(&name, &principal) {
        Ok(metrics) => metrics,
        Err(failure) => return failure.into_response(),
    };
    let Query(MetricsQuery { range, worker }) = match Query::try_from_uri(&uri) {
        Ok(query) => query,
        Err(rejection) => {
            let why = format!("query: {}", rejection.body_text());
            return supervisor::Error::Invalid(why).into_response();
        }
    };
    let range = range.as_deref().unwrap_or("24h");
    let Some(range) = supervisor::MetricsRange::parse(range) else {
        let why = format!("query: range {range:?} is not 24h, 7d or 30d");
        return supervisor::Error::Invalid(why).into_response();
    };
    if let Some(worker) = worker.as_deref()
        && !metrics.knows(worker)
    {
        let why = format!("App {name} has no Worker {worker}");
        return supervisor::Error::NotFound(why).into_response();
    }
    let Some(place) = reads.place(caller).await else {
        let why = "other metrics reads are being answered; try again".to_string();
        let mut busy = error(StatusCode::SERVICE_UNAVAILABLE, why);
        let after = HeaderValue::from_static("10");
        busy.headers_mut().insert(header::RETRY_AFTER, after);
        return busy;
    };
    match metrics.body(range, worker, place).await {
        Ok((body, place)) => reads.send(body, place),
        Err(failure) => failure.into_response(),
    }
}

/// `GET /apps/{name}/workers`'s body.
#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct AppWorkers {
    app: String,
    version: Option<String>,
    owner: Option<String>,
    managed_by: Option<crate::app::ManagedBy>,
    durable_object_classes: Vec<crate::app_config::ClassId>,
    workers: Vec<CommittedWorker>,
}

/// One Worker of [`AppWorkers`]: its view and its Artifact's config.
#[derive(Serialize)]
struct CommittedWorker {
    #[serde(flatten)]
    view: supervisor::WorkerView,
    /// Shared by the Workers that name one Artifact.
    config: Arc<serde_json::Map<String, Value>>,
}

async fn update_app(
    State(supervisor): State<Arc<Supervisor>>,
    Path(name): Path<String>,
    Leased(authority): Leased,
    JsonBody(patch): JsonBody<Patch>,
) -> Response {
    if let Err(refused) = patch.refused() {
        return supervisor::Error::Invalid(refused).into_response();
    }
    respond(supervisor.update(&name, patch, authority).await)
}

async fn rotate_storage_credentials(
    State(supervisor): State<Arc<Supervisor>>,
    Path(name): Path<String>,
    Leased(authority): Leased,
) -> Response {
    respond(
        supervisor
            .rotate_storage_credentials(&name, authority)
            .await,
    )
}

async fn delete_app(
    State(supervisor): State<Arc<Supervisor>>,
    Path(name): Path<String>,
    Leased(authority): Leased,
) -> Response {
    no_content(supervisor.delete(&name, authority).await)
}

async fn stage(
    State(supervisor): State<Arc<Supervisor>>,
    Leased(authority): Leased,
    body: Result<Json<Box<RawValue>>, JsonRejection>,
) -> Response {
    if let Ok(Json(body)) = &body
        && let Err(refused) = artifact::limits::check_encoded(body)
    {
        return supervisor::Error::Invalid(refused).into_response();
    }
    let decoded = body.and_then(|Json(body)| Json::<Artifact>::from_bytes(body.get().as_bytes()));
    let Json(artifact) = match decoded {
        Ok(body) => body,
        Err(rejection) => {
            let status = match rejection.status() {
                StatusCode::PAYLOAD_TOO_LARGE => StatusCode::PAYLOAD_TOO_LARGE,
                _ => StatusCode::BAD_REQUEST,
            };
            return error(status, rejection.body_text());
        }
    };
    match supervisor.stage(artifact, authority).await {
        Ok(id) => (StatusCode::CREATED, Json(json!({ "id": id }))).into_response(),
        Err(failure) => failure.into_response(),
    }
}

async fn stage_asset(
    State(supervisor): State<Arc<Supervisor>>,
    Path(digest): Path<String>,
    Leased(authority): Leased,
    body: Result<Bytes, axum::extract::rejection::BytesRejection>,
) -> Response {
    let body = match body {
        Ok(body) => body,
        Err(rejection) => return error(rejection.status(), rejection.body_text()),
    };
    no_content(supervisor.stage_asset(&digest, body, authority).await)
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
    /// The tags of the App's machine on the tailnet.
    #[serde(default)]
    app_tags: Option<Vec<String>>,
    /// Worker vars this Commit adds to the Artifact's own.
    #[serde(default)]
    vars: BTreeMap<String, String>,
    /// Native App secrets by Worker script and binding name. Never enter Deployed.
    #[serde(default)]
    secrets: crate::secrets::commit_sets::SecretBindings,
    /// App settings to acknowledge with the Worker Config.
    #[serde(default)]
    settings: Option<crate::app::CommitSettings>,
    /// The git commit the deploy was made from. Only the deploy history
    /// keeps it: it is no part of the Commit.
    #[serde(default)]
    source: Option<crate::deploys::Source>,
    /// The tailnet destinations the App may call.
    #[serde(default)]
    outbound: Vec<crate::outbound::policy::Destination>,
    /// The shape from before per-Worker exposure, refused by name.
    #[serde(default)]
    artifacts: Retired,
}

impl CommitRequest {
    /// The Commit it asks for.
    fn into_commit(
        self,
    ) -> Result<
        (
            Deployed,
            crate::secrets::commit_sets::SecretBindings,
            Option<crate::app::CommitSettings>,
        ),
        supervisor::Error,
    > {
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
        let outbound =
            crate::outbound::policy::declared(self.outbound).map_err(supervisor::Error::Invalid)?;
        Ok((
            Deployed {
                workers,
                vars: self.vars,
                secrets: None,
                default_script: self.default_script,
                app_tags: self.app_tags,
                outbound,
            },
            self.secrets,
            self.settings,
        ))
    }
}

async fn commit(
    State(supervisor): State<Arc<Supervisor>>,
    Path(name): Path<String>,
    Leased(authority): Leased,
    request: Result<Json<CommitRequest>, JsonRejection>,
) -> Response {
    let mut request = match request {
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
    let source = request.source.take();
    if let Some(refused) = source.as_ref().and_then(crate::deploys::Source::refused) {
        return supervisor::Error::Invalid(refused.into()).into_response();
    }
    let (commit, secrets, settings) = match request.into_commit() {
        Ok(commit) => commit,
        Err(refused) => return refused.into_response(),
    };
    // A disconnected caller must not abandon a live candidate or Registry CAS.
    let app_name = name.clone();
    let committed = tokio::spawn(async move {
        supervisor
            .commit(&app_name, commit, secrets, settings, source, authority)
            .await
    })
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

impl IntoResponse for supervisor::operator::OperatorError {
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
            Self::Unauthorized(message) => unauthorized(&message),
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

/// Runs `work` to its end in a task of its own, so a caller that disconnects
/// can't part a write the bucket accepted from organismd's view of it.
async fn settled<T: Send + 'static>(
    work: impl Future<Output = Result<T, supervisor::Error>> + Send + 'static,
) -> Result<T, supervisor::Error> {
    tokio::spawn(work)
        .await
        .unwrap_or_else(|error| Err(supervisor::Error::Internal(error.into())))
}

fn error(status: StatusCode, message: String) -> Response {
    (status, Json(json!({ "error": message }))).into_response()
}
