//! organismd's HTTP/JSON API.

use std::sync::Arc;

use axum::Json;
use axum::Router;
use axum::extract::rejection::JsonRejection;
use axum::extract::{Path, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use axum::routing::get;
use serde_json::json;

use crate::app::App;
use crate::supervisor::{self, Supervisor};

pub fn router(supervisor: Arc<Supervisor>) -> Router {
    Router::new()
        .route("/status", get(status))
        .route("/apps", axum::routing::post(create_app))
        .route("/apps/{name}", get(get_app).delete(delete_app))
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
    match supervisor.create(app) {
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
