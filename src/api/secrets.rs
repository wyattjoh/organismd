//! The secret broker's routes: setting an App's secrets and issuing and
//! revoking its App tokens on the API, and the secrets endpoint Nodes'
//! Workers call over loopback on a listener of its own.

use std::collections::BTreeMap;
use std::sync::Arc;

use axum::Json;
use axum::Router;
use axum::extract::{Extension, Path, State};
use axum::http::{HeaderMap, StatusCode, header};
use axum::response::{IntoResponse, Response};
use axum::routing::{delete, get, post};
use serde_json::json;

use super::state::Leased;
use super::{JsonBody, bearer, error, no_content, respond, scope_of, unauthorized};
use crate::access::Principal;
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
    JsonBody(secrets): JsonBody<BTreeMap<String, String>>,
) -> Response {
    let names: Vec<String> = secrets.keys().cloned().collect();
    let set = supervisor.set_secrets(&name, secrets, claim).await;
    respond(set.map(|()| json!({ "app": name, "names": names })))
}

async fn issue(State(supervisor): Shared, Path(name): Path<String>) -> Response {
    match supervisor.issue_token(&name).await {
        Ok(issued) => (StatusCode::CREATED, no_store(), Json(issued)).into_response(),
        Err(failure) => failure.into_response(),
    }
}

/// Revokes the tokens Commits issued for Deployments the App no longer
/// serves, once every Node serves its last Commit's Version.
async fn cleanup(
    State(supervisor): Shared,
    Extension(principal): Extension<Principal>,
    Path(name): Path<String>,
) -> Response {
    let revoked = supervisor
        .clean_up_tokens(&name, scope_of(&principal))
        .await;
    respond(revoked.map(|revoked| json!({ "revoked": revoked })))
}

async fn revoke(State(supervisor): Shared, Path((name, id)): Path<(String, String)>) -> Response {
    no_content(supervisor.revoke_token(&name, &id).await)
}

/// Answers the App's secrets to a bearer of one of its App tokens, and the
/// same 401 to every other caller, so a refusal says nothing about why.
async fn fetch(
    State(supervisor): Shared,
    Path(name): Path<String>,
    headers: HeaderMap,
) -> Response {
    let fetched = match bearer(&headers) {
        Some(token) => supervisor.fetch_secrets(&name, token).await,
        None => Ok(None),
    };
    match fetched {
        Ok(Some(secrets)) => (no_store(), Json(json!({ "secrets": secrets }))).into_response(),
        Ok(None) => unauthorized("a valid App token is required"),
        Err(failure) => error(StatusCode::INTERNAL_SERVER_ERROR, format!("{failure:#}")),
    }
}

fn no_store() -> [(header::HeaderName, &'static str); 1] {
    [(header::CACHE_CONTROL, "no-store")]
}
