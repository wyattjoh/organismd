//! The State service's routes: one per operation of Alchemy's StateService,
//! at the paths Alchemy's own HTTP state store uses, plus the Stack lease.
//! State writes name their Stack lease in the `Organism-Stack-Lease` header.

use std::sync::Arc;
use std::time::Duration;

use axum::Json;
use axum::Router;
use axum::extract::rejection::JsonRejection;
use axum::extract::{Path, Query, State};
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::get;
use bytes::Bytes;
use serde::Deserialize;
use serde_json::Value;

use super::error;
use crate::state::{DEFAULT_TTL, STATE_STORE_VERSION, Stacks};

/// The header a state write, renewal or release presents its lease token in.
pub const LEASE_HEADER: &str = "organism-stack-lease";

pub fn router(stacks: Arc<Stacks>) -> Router {
    Router::new()
        .route("/version", get(version))
        .route("/state/stacks", get(list_stacks))
        .route("/state/stacks/{stack}", axum::routing::delete(delete_stack))
        .route("/state/stacks/{stack}/stages", get(list_stages))
        .route("/state/stacks/{stack}/stages/{stage}/resources", get(list))
        .route(
            "/state/stacks/{stack}/stages/{stage}/resources/{fqn}",
            get(get_resource).put(set_resource).delete(delete_resource),
        )
        .route(
            "/state/stacks/{stack}/stages/{stage}/replaced-resources",
            get(replaced),
        )
        .route(
            "/state/stacks/{stack}/stages/{stage}/output",
            get(get_output).put(set_output),
        )
        .route(
            "/state/stacks/{stack}/stages/{stage}/lease",
            axum::routing::post(acquire).put(renew).delete(release),
        )
        .with_state(stacks)
}

type Shared = State<Arc<Stacks>>;

fn token(headers: &HeaderMap) -> Option<&str> {
    headers
        .get(LEASE_HEADER)
        .and_then(|value| value.to_str().ok())
}

fn respond<T: serde::Serialize>(result: Result<T, crate::supervisor::Error>) -> Response {
    match result {
        Ok(body) => Json(body).into_response(),
        Err(failure) => failure.into_response(),
    }
}

fn no_content(result: Result<(), crate::supervisor::Error>) -> Response {
    match result {
        Ok(()) => StatusCode::NO_CONTENT.into_response(),
        Err(failure) => failure.into_response(),
    }
}

/// Alchemy's `getVersion`: the state store contract this service implements.
async fn version() -> Response {
    Json(serde_json::json!({ "version": STATE_STORE_VERSION })).into_response()
}

async fn list_stacks(State(stacks): Shared) -> Response {
    respond(stacks.stacks().await)
}

async fn list_stages(State(stacks): Shared, Path(stack): Path<String>) -> Response {
    respond(stacks.stages(&stack).await)
}

async fn list(State(stacks): Shared, Path((stack, stage)): Path<(String, String)>) -> Response {
    respond(stacks.list(&stack, &stage).await)
}

/// The resource's state, or `null` when there is none; a missing resource is
/// never a 404, so a wrong path can't read as empty state.
async fn get_resource(
    State(stacks): Shared,
    Path((stack, stage, fqn)): Path<(String, String, String)>,
) -> Response {
    respond(stacks.get(&stack, &stage, &fqn).await)
}

async fn set_resource(
    State(stacks): Shared,
    Path((stack, stage, fqn)): Path<(String, String, String)>,
    headers: HeaderMap,
    body: Result<Json<Value>, JsonRejection>,
) -> Response {
    let Json(value) = match body {
        Ok(body) => body,
        Err(rejection) => return error(StatusCode::BAD_REQUEST, rejection.body_text()),
    };
    let set = stacks
        .set(&stack, &stage, &fqn, token(&headers), &value)
        .await;
    respond(set.map(|()| value))
}

async fn delete_resource(
    State(stacks): Shared,
    Path((stack, stage, fqn)): Path<(String, String, String)>,
    headers: HeaderMap,
) -> Response {
    no_content(stacks.delete(&stack, &stage, &fqn, token(&headers)).await)
}

async fn replaced(State(stacks): Shared, Path((stack, stage)): Path<(String, String)>) -> Response {
    respond(stacks.replaced(&stack, &stage).await)
}

async fn get_output(
    State(stacks): Shared,
    Path((stack, stage)): Path<(String, String)>,
) -> Response {
    respond(stacks.output(&stack, &stage).await)
}

async fn set_output(
    State(stacks): Shared,
    Path((stack, stage)): Path<(String, String)>,
    headers: HeaderMap,
    body: Result<Json<Value>, JsonRejection>,
) -> Response {
    let Json(value) = match body {
        Ok(body) => body,
        Err(rejection) => return error(StatusCode::BAD_REQUEST, rejection.body_text()),
    };
    let set = stacks
        .set_output(&stack, &stage, token(&headers), &value)
        .await;
    respond(set.map(|()| value))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct StageQuery {
    stage: Option<String>,
}

async fn delete_stack(
    State(stacks): Shared,
    Path(stack): Path<String>,
    Query(query): Query<StageQuery>,
    headers: HeaderMap,
) -> Response {
    no_content(
        stacks
            .delete_stack(&stack, query.stage.as_deref(), token(&headers))
            .await,
    )
}

#[derive(Deserialize, Default)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct AcquireRequest {
    ttl_seconds: Option<u64>,
    /// Names the deploy in the refusal another one gets.
    holder: Option<String>,
}

/// Takes the Stack lease. The body is optional.
async fn acquire(
    State(stacks): Shared,
    Path((stack, stage)): Path<(String, String)>,
    body: Bytes,
) -> Response {
    let request = match body.is_empty() {
        true => AcquireRequest::default(),
        false => match serde_json::from_slice::<AcquireRequest>(&body) {
            Ok(request) => request,
            Err(rejection) => return error(StatusCode::BAD_REQUEST, rejection.to_string()),
        },
    };
    let ttl = request.ttl_seconds.map_or(DEFAULT_TTL, Duration::from_secs);
    let holder = request
        .holder
        .unwrap_or_else(|| "an unnamed deploy".to_string());
    match stacks.acquire(&stack, &stage, ttl, holder).await {
        Ok(grant) => (StatusCode::CREATED, Json(grant)).into_response(),
        Err(failure) => failure.into_response(),
    }
}

async fn renew(
    State(stacks): Shared,
    Path((stack, stage)): Path<(String, String)>,
    headers: HeaderMap,
) -> Response {
    respond(stacks.renew(&stack, &stage, token(&headers)).await)
}

async fn release(
    State(stacks): Shared,
    Path((stack, stage)): Path<(String, String)>,
    headers: HeaderMap,
) -> Response {
    no_content(stacks.release(&stack, &stage, token(&headers)).await)
}
