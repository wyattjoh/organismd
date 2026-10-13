//! Minting, listing and revoking API tokens (ADR 0016), an admin's alone:
//! `organismctl token` reaches them over the Unix socket.

use std::sync::Arc;

use axum::Json;
use axum::Router;
use axum::extract::{Path, State};
use axum::http::{StatusCode, header};
use axum::response::{IntoResponse, Response};
use axum::routing::{delete, post};

use super::{JsonBody, no_content};
use crate::access::{ApiTokens, NewToken};

type Shared = State<Arc<ApiTokens>>;

pub fn router(tokens: Arc<ApiTokens>) -> Router {
    Router::new()
        .route("/api-tokens", post(create).get(list))
        .route("/api-tokens/{id}", delete(revoke))
        .with_state(tokens)
}

/// Mints a token; its value is in this answer alone.
async fn create(State(tokens): Shared, JsonBody(request): JsonBody<NewToken>) -> Response {
    match tokens.create(request).await {
        Ok(minted) => (
            StatusCode::CREATED,
            [(header::CACHE_CONTROL, "no-store")],
            Json(minted),
        )
            .into_response(),
        Err(failure) => failure.into_response(),
    }
}

async fn list(State(tokens): Shared) -> Response {
    Json(tokens.list()).into_response()
}

async fn revoke(State(tokens): Shared, Path(id): Path<String>) -> Response {
    no_content(tokens.revoke(&id).await)
}
