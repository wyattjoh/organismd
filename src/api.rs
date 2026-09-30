//! organismd's HTTP/JSON API.

use std::sync::Arc;

use axum::Json;
use axum::Router;
use axum::extract::rejection::JsonRejection;
use axum::extract::{DefaultBodyLimit, Path, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use serde::Deserialize;
use serde_json::json;

use crate::app::App;
use crate::artifact::Artifact;
use crate::supervisor::{self, Supervisor};

/// The largest Artifact the API accepts, wasm included.
const MAX_ARTIFACT_BYTES: usize = 64 * 1024 * 1024;

pub fn router(supervisor: Arc<Supervisor>) -> Router {
    Router::new()
        .route("/status", get(status))
        .route("/apps", axum::routing::post(create_app))
        .route("/apps/{name}", get(get_app).delete(delete_app))
        .route("/apps/{name}/commit", post(commit))
        .route(
            "/artifacts",
            post(stage).layer(DefaultBodyLimit::max(MAX_ARTIFACT_BYTES)),
        )
        .with_state(supervisor)
}

async fn status(State(supervisor): State<Arc<Supervisor>>) -> Response {
    Json(json!({ "apps": supervisor.list() })).into_response()
}

async fn create_app(
    State(supervisor): State<Arc<Supervisor>>,
    body: Result<Json<App>, JsonRejection>,
) -> Response {
    let Json(app) = match body {
        Ok(body) => body,
        Err(rejection) => return error(StatusCode::BAD_REQUEST, rejection.body_text()),
    };
    match supervisor.create(app).await {
        Ok(view) => (StatusCode::CREATED, Json(view)).into_response(),
        Err(failure) => failure.into_response(),
    }
}

async fn get_app(State(supervisor): State<Arc<Supervisor>>, Path(name): Path<String>) -> Response {
    match supervisor.get(&name) {
        Some(view) => Json(view).into_response(),
        None => error(StatusCode::NOT_FOUND, format!("App {name} does not exist")),
    }
}

async fn delete_app(
    State(supervisor): State<Arc<Supervisor>>,
    Path(name): Path<String>,
) -> Response {
    match supervisor.delete(&name).await {
        Ok(()) => StatusCode::NO_CONTENT.into_response(),
        Err(failure) => failure.into_response(),
    }
}

async fn stage(
    State(supervisor): State<Arc<Supervisor>>,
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
    match supervisor.stage(artifact).await {
        Ok(id) => (StatusCode::CREATED, Json(json!({ "id": id }))).into_response(),
        Err(failure) => failure.into_response(),
    }
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct CommitRequest {
    artifact: String,
}

async fn commit(
    State(supervisor): State<Arc<Supervisor>>,
    Path(name): Path<String>,
    body: Result<Json<CommitRequest>, JsonRejection>,
) -> Response {
    let Json(request) = match body {
        Ok(body) => body,
        Err(rejection) => return error(StatusCode::BAD_REQUEST, rejection.body_text()),
    };
    match supervisor.commit(&name, &request.artifact).await {
        Ok(version) => Json(json!({
            "app": name,
            "artifact": request.artifact,
            "version": version,
        }))
        .into_response(),
        Err(failure) => failure.into_response(),
    }
}

impl IntoResponse for supervisor::Error {
    fn into_response(self) -> Response {
        match self {
            Self::Invalid(message) => error(StatusCode::BAD_REQUEST, message),
            Self::NotFound(message) => error(StatusCode::NOT_FOUND, message),
            Self::Conflict(message) => error(StatusCode::CONFLICT, message),
            Self::Internal(failure) => {
                error(StatusCode::INTERNAL_SERVER_ERROR, format!("{failure:#}"))
            }
        }
    }
}

fn error(status: StatusCode, message: String) -> Response {
    (status, Json(json!({ "error": message }))).into_response()
}
