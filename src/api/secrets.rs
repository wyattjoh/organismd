//! The secret broker's routes: setting an App's secrets and issuing and
//! revoking its App tokens on the API, and the secrets endpoint Nodes'
//! Workers call over loopback on a listener of its own.

use std::collections::BTreeMap;
use std::sync::Arc;

use axum::Json;
use axum::Router;
use axum::extract::rejection::JsonRejection;
use axum::extract::{Extension, Path, State};
use axum::http::{HeaderMap, HeaderValue, StatusCode, header};
use axum::response::{IntoResponse, Response};
use axum::routing::{delete, get, post};
use serde_json::json;

use super::error;
use super::state::Leased;
use crate::state::Stacks;
use crate::supervisor::Supervisor;

type Shared = State<Arc<Supervisor>>;

/// The API's secret routes.
pub fn router(supervisor: Arc<Supervisor>, stacks: Arc<Stacks>) -> Router {
    Router::new()
        .route(
            "/apps/{name}/secrets",
            axum::routing::put(set).layer(Extension(stacks)),
        )
        .route("/apps/{name}/tokens", post(issue))
        .route("/apps/{name}/tokens/cleanup", post(cleanup))
        .route("/apps/{name}/tokens/{id}", delete(revoke))
        .with_state(supervisor)
}

/// The secrets endpoint, the only route on the broker's listener.
pub fn broker(supervisor: Arc<Supervisor>) -> Router {
    Router::new()
        .route("/apps/{name}/secrets", get(fetch))
        .with_state(supervisor)
}

async fn set(
    State(supervisor): Shared,
    Path(name): Path<String>,
    Leased(claim): Leased,
    body: Result<Json<BTreeMap<String, String>>, JsonRejection>,
) -> Response {
    let Json(secrets) = match body {
        Ok(body) => body,
        Err(rejection) => return error(StatusCode::BAD_REQUEST, rejection.body_text()),
    };
    let names: Vec<String> = secrets.keys().cloned().collect();
    match supervisor.set_secrets(&name, secrets, claim).await {
        Ok(()) => Json(json!({ "app": name, "names": names })).into_response(),
        Err(failure) => failure.into_response(),
    }
}

async fn issue(State(supervisor): Shared, Path(name): Path<String>) -> Response {
    match supervisor.issue_token(&name).await {
        Ok(issued) => (StatusCode::CREATED, no_store(), Json(issued)).into_response(),
        Err(failure) => failure.into_response(),
    }
}

/// Revokes the tokens Commits issued for Deployments the App no longer
/// serves, once every Node serves its last Commit's Version.
async fn cleanup(State(supervisor): Shared, Path(name): Path<String>) -> Response {
    match supervisor.clean_up_tokens(&name).await {
        Ok(revoked) => Json(json!({ "revoked": revoked })).into_response(),
        Err(failure) => failure.into_response(),
    }
}

async fn revoke(State(supervisor): Shared, Path((name, id)): Path<(String, String)>) -> Response {
    match supervisor.revoke_token(&name, &id).await {
        Ok(()) => StatusCode::NO_CONTENT.into_response(),
        Err(failure) => failure.into_response(),
    }
}

/// Answers the App's secrets to a bearer of one of its App tokens, and the
/// same 401 to every other caller, so a refusal says nothing about why.
async fn fetch(
    State(supervisor): Shared,
    Path(name): Path<String>,
    headers: HeaderMap,
) -> Response {
    let presented = headers
        .get(header::AUTHORIZATION)
        .and_then(|value| value.to_str().ok())
        .and_then(|value| value.strip_prefix("Bearer "));
    let fetched = match presented {
        Some(token) => supervisor.fetch_secrets(&name, token).await,
        None => Ok(None),
    };
    match fetched {
        Ok(Some(secrets)) => (no_store(), Json(json!({ "secrets": secrets }))).into_response(),
        Ok(None) => {
            let mut response = error(
                StatusCode::UNAUTHORIZED,
                "a valid App token is required".to_string(),
            );
            response
                .headers_mut()
                .insert(header::WWW_AUTHENTICATE, HeaderValue::from_static("Bearer"));
            response
        }
        Err(failure) => error(StatusCode::INTERNAL_SERVER_ERROR, format!("{failure:#}")),
    }
}

fn no_store() -> [(header::HeaderName, &'static str); 1] {
    [(header::CACHE_CONTROL, "no-store")]
}
