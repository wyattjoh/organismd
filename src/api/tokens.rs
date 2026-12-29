//! Minting, listing and revoking API tokens (ADR 0016), an admin's alone:
//! `organismctl token` reaches them over the Unix socket.

use std::sync::Arc;

use axum::Json;
use axum::Router;
use axum::extract::{Extension, Path, State};
use axum::http::{StatusCode, header};
use axum::response::{IntoResponse, Response};
use axum::routing::{delete, post};

use super::{JsonBody, no_content};
use crate::access::{ApiTokens, NewToken, Validity};
use crate::state::Stacks;
use crate::supervisor::Error;

type Shared = State<Tokens>;

#[derive(Clone)]
struct Tokens {
    tokens: Arc<ApiTokens>,
    stacks: Arc<Stacks>,
}

pub fn router(tokens: Arc<ApiTokens>, stacks: Arc<Stacks>) -> Router {
    Router::new()
        .route("/api-tokens", post(create).get(list))
        .route("/api-tokens/{id}", delete(revoke))
        .with_state(Tokens { tokens, stacks })
}

/// Mints a token; its value is in this answer alone.
async fn create(
    State(Tokens { tokens, .. }): Shared,
    Extension(validity): Extension<Validity>,
    JsonBody(request): JsonBody<NewToken>,
) -> Response {
    match tokens.create(request, &validity).await {
        Ok(minted) => (
            StatusCode::CREATED,
            [(header::CACHE_CONTROL, "no-store")],
            Json(minted),
        )
            .into_response(),
        Err(failure) => failure.into_response(),
    }
}

async fn list(State(Tokens { tokens, .. }): Shared) -> Response {
    Json(tokens.list()).into_response()
}

/// Revokes a token and ends the Stack leases it took. Revoking one already
/// gone ends the leases an earlier revocation failed to, and is a 404 when
/// there are none.
async fn revoke(
    State(Tokens { tokens, stacks }): Shared,
    Extension(validity): Extension<Validity>,
    Path(id): Path<String>,
) -> Response {
    // A disconnected caller must not leave a revoked token's leases behind.
    let revoked = tokio::spawn(async move {
        let revoked = tokens.revoke(&id, &validity).await;
        if !matches!(revoked, Ok(()) | Err(Error::NotFound(_))) {
            return revoked;
        }
        match stacks.end_leases(&id).await {
            Ok(0) => revoked,
            Ok(_) => Ok(()),
            Err(error) => Err(Error::Internal(anyhow::anyhow!(
                "API token {id} is revoked, but not every Stack lease it took has ended; revoke it again: {}",
                error.message()
            ))),
        }
    })
    .await
    .unwrap_or_else(|error| Err(Error::Internal(error.into())));
    no_content(revoked)
}
