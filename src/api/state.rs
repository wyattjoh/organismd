//! The State service's routes: one per operation of Alchemy's StateService,
//! at the paths Alchemy's own HTTP state store uses, plus the Stack lease.
//! State writes name their Stack lease in the `Organism-Stack-Lease` header.

use std::collections::HashMap;
use std::convert::Infallible;
use std::sync::Arc;
use std::time::Duration;

use axum::extract::{Extension, FromRequestParts, MatchedPath, Path, Query, Request, State};
use axum::http::request::Parts;
use axum::http::{HeaderMap, StatusCode};
use axum::middleware::{self, Next};
use axum::response::{IntoResponse, Response};
use axum::routing::get;
use axum::{Json, Router};
use bytes::Bytes;
use percent_encoding::percent_decode_str;
use serde::Deserialize;
use serde_json::Value;

use super::{JsonBody, error, no_content, respond, settled};
use crate::access::{self, Capability, Principal, Validity};
use crate::app::ManagedBy;
use crate::state::{Authority, Claim, DEFAULT_TTL, Presented, STATE_STORE_VERSION, Stacks};
use crate::supervisor::Error;

/// The header a state write, renewal or release presents its lease token in.
pub const LEASE_HEADER: &str = "organism-stack-lease";
/// The stack and stage whose lease a request that changes an App presents in
/// [`LEASE_HEADER`], each percent-encoded.
pub const STACK_HEADER: &str = "organism-stack";
pub const STAGE_HEADER: &str = "organism-stage";

/// What a request that changes an App acts under: how long its API token
/// lasts and the Stack lease it presents, if any, read with the [`Stacks`]
/// the router carries as an extension. Only an admin's request may have none
/// of the three headers, such as an operator's; one with some of them, or
/// with one that doesn't read, is refused as malformed. A deploy token must present a lease of its Scope,
/// and its claim then reaches only Apps that Scope's stages manage.
pub struct Leased(pub Authority);

impl<S: Send + Sync> FromRequestParts<S> for Leased {
    type Rejection = Response;

    async fn from_request_parts(parts: &mut Parts, _: &S) -> Result<Self, Self::Rejection> {
        let stacks = parts
            .extensions
            .get::<Arc<Stacks>>()
            .expect("the router carries the State service");
        let principal = parts
            .extensions
            .get::<Principal>()
            .expect("every request carries its principal");
        let validity = validity(parts);
        let scoped = |claim: Option<Claim>| -> Result<Option<Claim>, Error> {
            let Some(scope) = principal.scope() else {
                return Ok(claim);
            };
            let Some(claim) = claim else {
                return Err(Error::Forbidden(format!(
                    "a deploy token must present a Stack lease of its Scope ({}) in {LEASE_HEADER}, {STACK_HEADER} and {STAGE_HEADER}",
                    scope.describe()
                )));
            };
            claim.scoped(scope.clone()).map(Some)
        };
        claim(stacks, &parts.headers, &validity)
            .and_then(scoped)
            .map(|claim| Leased(Authority::new(claim, validity)))
            .map_err(IntoResponse::into_response)
    }
}

fn validity(parts: &Parts) -> Validity {
    (parts.extensions.get::<Validity>())
        .expect("every request carries how long its access lasts")
        .clone()
}

/// The Stack lease token a State request presents, if any, and how long the
/// request's access lasts.
impl<S: Send + Sync> FromRequestParts<S> for Presented {
    type Rejection = Infallible;

    async fn from_request_parts(parts: &mut Parts, _: &S) -> Result<Self, Self::Rejection> {
        Ok(Self {
            lease: token(&parts.headers).map(str::to_string),
            validity: validity(parts),
        })
    }
}

fn claim(
    stacks: &Arc<Stacks>,
    headers: &HeaderMap,
    validity: &Validity,
) -> Result<Option<Claim>, Error> {
    let named = |header: &str| -> Result<Option<String>, Error> {
        let Some(value) = headers.get(header) else {
            return Ok(None);
        };
        let decoded = value
            .to_str()
            .ok()
            .and_then(|value| percent_decode_str(value).decode_utf8().ok())
            .ok_or_else(|| Error::Invalid(format!("{header}: not a percent-encoded UTF-8 name")))?;
        Ok(Some(decoded.into_owned()))
    };
    let (stack, stage) = (named(STACK_HEADER)?, named(STAGE_HEADER)?);
    // A token that doesn't read as text is a malformed lease, never none.
    let token = match headers.get(LEASE_HEADER) {
        None => None,
        Some(value) => Some(
            value
                .to_str()
                .map_err(|_| Error::Invalid(format!("{LEASE_HEADER}: not a Stack lease token")))?,
        ),
    };
    let Some(token) = token else {
        return match (stack, stage) {
            (None, None) => Ok(None),
            _ => Err(Error::Invalid(format!(
                "{STACK_HEADER} and {STAGE_HEADER} name a Stack lease, whose token {LEASE_HEADER} must present"
            ))),
        };
    };
    let (Some(stack), Some(stage)) = (stack, stage) else {
        return Err(Error::Invalid(format!(
            "a Stack lease presented in {LEASE_HEADER} needs its stack in {STACK_HEADER} and its stage in {STAGE_HEADER}"
        )));
    };
    let claim = Claim::new(
        stacks.clone(),
        ManagedBy { stack, stage },
        Presented {
            lease: Some(token.to_string()),
            validity: validity.clone(),
        },
    )?;
    Ok(Some(claim))
}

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
        .route(
            "/state/stacks/{stack}/stages/{stage}/digest-key",
            get(digest_key),
        )
        // Every route above names its stage; a deploy token reaches only
        // its Scope's.
        .route_layer(middleware::from_fn(stage_in_scope))
        .with_state(stacks)
}

/// Refuses a deploy token, on every route naming a stack's stage, a stage
/// outside its Scope, before the route reads, writes or leases anything.
async fn stage_in_scope(
    Extension(principal): Extension<Principal>,
    matched: MatchedPath,
    params: Option<Path<HashMap<String, String>>>,
    request: Request,
    next: Next,
) -> Response {
    let Some(scope) = principal.scope() else {
        return next.run(request).await;
    };
    let params = params.map(|Path(params)| params).unwrap_or_default();
    let named = matched.as_str().contains("{stage}");
    let checked = match (params.get("stack"), params.get("stage")) {
        (Some(stack), Some(stage)) => access::reach_stage(Some(scope), stack, stage),
        // Fails closed: a stage route whose names didn't read is refused.
        _ if named => Err(Error::Forbidden(
            "the stack and stage of this route could not be read".to_string(),
        )),
        _ => Ok(()),
    };
    if let Err(refused) = checked {
        return refused.into_response();
    }
    next.run(request).await
}

type Shared = State<Arc<Stacks>>;

fn token(headers: &HeaderMap) -> Option<&str> {
    headers
        .get(LEASE_HEADER)
        .and_then(|value| value.to_str().ok())
}

/// Alchemy's `getVersion`: the state store contract this service implements.
async fn version() -> Response {
    Json(serde_json::json!({ "version": STATE_STORE_VERSION })).into_response()
}

/// Every stack with State, or for a deploy token its own alone.
async fn list_stacks(
    State(stacks): Shared,
    Extension(principal): Extension<Principal>,
) -> Response {
    let listed = stacks.stacks().await.map(|mut listed| {
        if let Some(scope) = principal.scope() {
            listed.retain(|stack| *stack == scope.stack);
        }
        listed
    });
    respond(listed)
}

/// The stack's stages, or for a deploy token those of its Scope alone.
async fn list_stages(
    State(stacks): Shared,
    Extension(principal): Extension<Principal>,
    Path(stack): Path<String>,
) -> Response {
    let scope = principal.scope();
    if let Some(scope) = scope
        && stack != scope.stack
    {
        return Error::Forbidden(format!(
            "stack {stack} is outside the deploy token's Scope ({})",
            scope.describe()
        ))
        .into_response();
    }
    let listed = stacks.stages(&stack).await.map(|mut listed| {
        if let Some(scope) = scope {
            listed.retain(|stage| scope.has_stage(stage));
        }
        listed
    });
    respond(listed)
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
    presented: Presented,
    JsonBody(value): JsonBody<Value>,
) -> Response {
    let set = stacks.set(&stack, &stage, &fqn, &presented, &value).await;
    respond(set.map(|()| value))
}

async fn delete_resource(
    State(stacks): Shared,
    Path((stack, stage, fqn)): Path<(String, String, String)>,
    presented: Presented,
) -> Response {
    no_content(stacks.delete(&stack, &stage, &fqn, &presented).await)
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
    presented: Presented,
    JsonBody(value): JsonBody<Value>,
) -> Response {
    let set = stacks.set_output(&stack, &stage, &presented, &value).await;
    respond(set.map(|()| value))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct StageQuery {
    stage: Option<String>,
}

async fn delete_stack(
    State(stacks): Shared,
    Extension(principal): Extension<Principal>,
    Path(stack): Path<String>,
    Query(query): Query<StageQuery>,
    presented: Presented,
) -> Response {
    if let Err(refused) = deletes_stack(&principal, &stack, query.stage.as_deref()) {
        return refused.into_response();
    }
    no_content(
        stacks
            .delete_stack(&stack, query.stage.as_deref(), &presented)
            .await,
    )
}

/// Refuses a deploy token a stage outside its Scope, and a whole stack
/// unless its Scope holds every stage (`*`) and allows `delete`.
fn deletes_stack(principal: &Principal, stack: &str, stage: Option<&str>) -> Result<(), Error> {
    let Some(scope) = principal.scope() else {
        return Ok(());
    };
    if let Some(stage) = stage {
        return access::reach_stage(Some(scope), stack, stage);
    }
    let whole = stack == scope.stack
        && scope.stages.iter().any(|stage| stage == "*")
        && scope.allows(Capability::Delete);
    if !whole {
        return Err(Error::Forbidden(format!(
            "deleting all of stack {stack}'s State needs a deploy token whose Scope holds its every stage (`*`) and allows `delete`, not one of {}",
            scope.describe()
        )));
    }
    Ok(())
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
    Extension(validity): Extension<Validity>,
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
    let taken =
        settled(async move { stacks.acquire(&stack, &stage, ttl, holder, &validity).await }).await;
    match taken {
        Ok(grant) => (StatusCode::CREATED, Json(grant)).into_response(),
        Err(failure) => failure.into_response(),
    }
}

async fn renew(
    State(stacks): Shared,
    Path((stack, stage)): Path<(String, String)>,
    presented: Presented,
) -> Response {
    respond(settled(async move { stacks.renew(&stack, &stage, &presented).await }).await)
}

/// The key a deploy holding the stage's live Stack lease keys its secrets
/// digests with; never cached.
async fn digest_key(
    State(stacks): Shared,
    Path((stack, stage)): Path<(String, String)>,
    presented: Presented,
) -> Response {
    match stacks.digest_key(&stack, &stage, &presented).await {
        Ok(key) => (
            [(axum::http::header::CACHE_CONTROL, "no-store")],
            Json(serde_json::json!({ "key": key })),
        )
            .into_response(),
        Err(failure) => failure.into_response(),
    }
}

async fn release(
    State(stacks): Shared,
    Path((stack, stage)): Path<(String, String)>,
    presented: Presented,
) -> Response {
    no_content(settled(async move { stacks.release(&stack, &stage, &presented).await }).await)
}
