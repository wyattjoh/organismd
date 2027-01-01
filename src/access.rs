//! Who may reach which route of the TCP API (ADR 0016): API tokens, each
//! with a role and, for a deploy token, a Scope of one Alchemy stack and its
//! stages, kept as SHA-256 hashes in the bucket.

use std::collections::{BTreeSet, HashMap};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use anyhow::Context as _;
use base64::Engine as _;
use base64::engine::general_purpose::URL_SAFE_NO_PAD as BASE64URL;
use object_store::path::Path;
use object_store::{PutMode, UpdateVersion};
use serde::{Deserialize, Serialize};
use tokio_util::sync::CancellationToken;

use crate::app::ManagedBy;
use crate::bucket::Bucket;
use crate::lease::now_ms;
use crate::supervisor::Error;
use crate::token::{hex, random, same_secret, sha256_hex};

/// Where the Organism's API tokens are kept, under `_organism/` so a new
/// holder of the Bucket lease keeps them (ADR 0006).
pub const DOCUMENT: &str = "_organism/api-tokens.json";

/// How many times one change to the tokens is tried.
const WRITE_ATTEMPTS: usize = 3;

/// What every API token starts with, so a secret scanner can match it.
const PREFIX: &str = "organism-api.";
const ID_BYTES: usize = 8;
const SECRET_BYTES: usize = 32;
const MAX_NAME_BYTES: usize = 64;

/// How long a wait for a token's expiry sleeps before it reads the clock
/// again, so a clock that was set forward ends the token's streams too.
const EXPIRY_RECHECK: Duration = Duration::from_secs(60);

/// What an API token may do.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub enum Role {
    /// Every route, as the Unix socket.
    Admin,
    /// The Organism's status and events and every App's view and Workers,
    /// for the console; nothing that reads State, secrets, Artifact configs
    /// or App data, and nothing that changes anything.
    Observer,
    /// The Apps, State and Stack leases of one Scope.
    Deploy,
}

/// What a deploy token may do beyond deploying its Scope's Apps.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub enum Capability {
    /// Create Apps (`POST /apps`).
    Create,
    /// Delete Apps, and a whole stack's State.
    Delete,
    /// Run Operator commands against its Apps' data.
    Operator,
}

impl Capability {
    fn name(self) -> &'static str {
        match self {
            Self::Create => "create",
            Self::Delete => "delete",
            Self::Operator => "operator",
        }
    }
}

/// What a deploy token reaches: the Apps one Alchemy stack's stages manage,
/// and those stages' State and Stack leases.
#[derive(Clone, Debug, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct Scope {
    /// Exactly one Alchemy stack.
    pub stack: String,
    /// Its stages, each an exact name or a prefix ending in `*`.
    pub stages: Vec<String>,
    /// The names a create may take, each an exact name or a prefix ending
    /// in `*`; any free name when unset.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub apps: Option<Vec<String>>,
    /// Capabilities beyond deploying, all off unless listed.
    #[serde(default, skip_serializing_if = "BTreeSet::is_empty")]
    pub allow: BTreeSet<Capability>,
}

impl Scope {
    /// Refuses a Scope naming no stack or stage, or a pattern with a `*`
    /// anywhere but at its end.
    pub fn validate(&self) -> Result<(), String> {
        if self.stack.is_empty() || self.stack.contains('*') {
            return Err("scope.stack: name exactly one Alchemy stack".to_string());
        }
        if self.stages.is_empty() {
            return Err("scope.stages: name at least one stage".to_string());
        }
        for stage in &self.stages {
            check_pattern("scope.stages", stage)?;
        }
        for app in self.apps.iter().flatten() {
            check_pattern("scope.apps", app)?;
        }
        Ok(())
    }

    /// Whether `stage` of the Scope's stack is one of its stages.
    pub fn has_stage(&self, stage: &str) -> bool {
        self.stages.iter().any(|pattern| matches(pattern, stage))
    }

    /// Whether the stack and stage `managed_by` names are in the Scope.
    pub fn covers(&self, managed_by: &ManagedBy) -> bool {
        managed_by.stack == self.stack && self.has_stage(&managed_by.stage)
    }

    /// Whether a create may take the name `app`.
    pub fn takes_name(&self, app: &str) -> bool {
        match &self.apps {
            None => true,
            Some(patterns) => patterns.iter().any(|pattern| matches(pattern, app)),
        }
    }

    pub fn allows(&self, capability: Capability) -> bool {
        self.allow.contains(&capability)
    }

    /// The Scope as a refusal names it.
    pub fn describe(&self) -> String {
        format!("stack {} stages {}", self.stack, self.stages.join(", "))
    }
}

fn check_pattern(field: &str, pattern: &str) -> Result<(), String> {
    let literal = pattern.strip_suffix('*').unwrap_or(pattern);
    if pattern.is_empty() || literal.contains('*') {
        return Err(format!(
            "{field}: {pattern:?} is neither a name nor a prefix ending in `*`"
        ));
    }
    Ok(())
}

/// Whether `value` is `pattern`, or starts with it less its trailing `*`.
fn matches(pattern: &str, value: &str) -> bool {
    match pattern.strip_suffix('*') {
        Some(prefix) => value.starts_with(prefix),
        None => pattern == value,
    }
}

/// Who sent a request: the Unix socket and an admin token are `Admin`.
#[derive(Clone, Debug)]
pub enum Principal {
    Admin,
    Observer,
    Deploy(Arc<Scope>),
}

impl Principal {
    /// The Scope a deploy token is confined to; `None` for anyone else.
    pub fn scope(&self) -> Option<&Arc<Scope>> {
        match self {
            Self::Deploy(scope) => Some(scope),
            Self::Admin | Self::Observer => None,
        }
    }

    /// Whether an App's error messages are this principal's to read. They are
    /// cleaned, but cleaning can miss (ADR 0036), so only an admin reads them:
    /// not an observer, and not a deploy token in its own Scope.
    pub fn reads_error_messages(&self) -> bool {
        matches!(self, Self::Admin)
    }

    /// Refuses unless the principal may reach routes of `reach`. A deploy
    /// token's Scope is checked by the route itself.
    pub fn permits(&self, reach: Reach) -> Result<(), Error> {
        let refused = |who: &str| Err(Error::Forbidden(format!("{who} may not use this route")));
        match (self, reach) {
            (Self::Admin, _) | (_, Reach::Everyone) => Ok(()),
            (Self::Observer, Reach::Observers) => Ok(()),
            (Self::Observer, _) => refused("an observer token"),
            (Self::Deploy(_), Reach::Deployers) => Ok(()),
            (Self::Deploy(scope), Reach::Capable(capability)) => match scope.allows(capability) {
                true => Ok(()),
                false => Err(Error::Forbidden(format!(
                    "the deploy token's Scope ({}) does not allow `{}`",
                    scope.describe(),
                    capability.name()
                ))),
            },
            (Self::Deploy(_), _) => refused("a deploy token"),
        }
    }
}

/// How long a request's access lasts: until its stored API token is revoked
/// or expires. The default never ends, for the Unix socket and the
/// break-glass token, which organismd doesn't store.
#[derive(Clone, Debug, Default)]
pub struct Validity(Option<StoredToken>);

/// The stored API token a request authenticated with.
#[derive(Clone, Debug)]
struct StoredToken {
    token: TokenRef,
    /// Cancelled once the token is revoked.
    revoked: CancellationToken,
}

/// A stored API token as a Stack lease it took records it.
#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct TokenRef {
    pub id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expires_at: Option<u64>,
}

impl Validity {
    /// The access of token `id`, and what revokes it.
    #[cfg(test)]
    pub(crate) fn revocable(id: &str) -> (Self, CancellationToken) {
        let revoked = CancellationToken::new();
        let token = TokenRef {
            id: id.to_string(),
            expires_at: None,
        };
        let stored = StoredToken {
            token,
            revoked: revoked.clone(),
        };
        (Self(Some(stored)), revoked)
    }

    /// The stored API token behind the access, if one is.
    pub fn token(&self) -> Option<TokenRef> {
        self.0.as_ref().map(|stored| stored.token.clone())
    }

    /// The id of the token whose end has ended the access, if it has.
    pub fn ended_by(&self) -> Option<&str> {
        let StoredToken { token, revoked } = self.0.as_ref()?;
        let expired = token.expires_at.is_some_and(|expires| expires <= now_ms());
        (expired || revoked.is_cancelled()).then_some(token.id.as_str())
    }

    /// Refuses once the access has ended.
    pub fn check(&self) -> Result<(), Error> {
        self.ended_by().map_or(Ok(()), |id| Err(ended_token(id)))
    }

    /// Resolves with the token's id once it is revoked or expires; never
    /// for access that doesn't end.
    pub async fn ended(self) -> String {
        let Some(StoredToken { token, revoked }) = self.0 else {
            return std::future::pending().await;
        };
        tokio::select! {
            _ = revoked.cancelled() => {}
            _ = expiry(token.expires_at) => {}
        }
        token.id
    }
}

/// The refusal of a request whose API token `id` ended before the request
/// did.
pub fn ended_token(id: &str) -> Error {
    Error::Unauthorized(format!(
        "API token {id} was revoked or expired before the request finished"
    ))
}

/// Resolves once the wall clock reaches `expires_at`, in Unix milliseconds.
async fn expiry(expires_at: Option<u64>) {
    let Some(expires_at) = expires_at else {
        return std::future::pending().await;
    };
    loop {
        let left = Duration::from_millis(expires_at.saturating_sub(now_ms()));
        if left.is_zero() {
            return;
        }
        tokio::time::sleep(left.min(EXPIRY_RECHECK)).await;
    }
}

/// Refuses a deploy token whose Scope doesn't reach App `app`, managed by
/// `managed_by`; an App no stack manages is an admin's alone.
pub fn reach_app(
    scope: Option<&Scope>,
    app: &str,
    managed_by: Option<&ManagedBy>,
) -> Result<(), Error> {
    let Some(scope) = scope else {
        return Ok(());
    };
    let Some(managed_by) = managed_by else {
        return Err(Error::Forbidden(format!(
            "App {app} is managed by no Alchemy stack, so only an admin reaches it"
        )));
    };
    if !scope.covers(managed_by) {
        return Err(out_of_scope(&format!("App {app}"), scope));
    }
    Ok(())
}

/// Refuses a deploy token whose Scope doesn't hold `stage` of `stack`.
pub fn reach_stage(scope: Option<&Scope>, stack: &str, stage: &str) -> Result<(), Error> {
    let Some(scope) = scope else {
        return Ok(());
    };
    if stack != scope.stack || !scope.has_stage(stage) {
        return Err(out_of_scope(&format!("stack {stack} stage {stage}"), scope));
    }
    Ok(())
}

fn out_of_scope(what: &str, scope: &Scope) -> Error {
    Error::Forbidden(format!(
        "{what} is outside the deploy token's Scope ({})",
        scope.describe()
    ))
}

/// Which principals besides an admin a route lets through; a route missing
/// from [`ROUTES`] is an admin's alone.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Reach {
    /// Every principal, each answered only what its Scope reaches.
    Everyone,
    /// Observers too; deploy tokens are refused.
    Observers,
    /// Deploy tokens too, within their Scope; observers are refused.
    Deployers,
    /// Deploy tokens whose Scope allows the capability, within it.
    Capable(Capability),
    /// Admins only.
    Admins,
}

/// Every route of the API and who reaches it. A test checks that every
/// route the routers declare is listed.
pub const ROUTES: &[(&str, &str, Reach)] = &[
    ("GET", "/version", Reach::Everyone),
    ("GET", "/status", Reach::Everyone),
    ("GET", "/tailnet/policy", Reach::Admins),
    ("GET", "/events", Reach::Observers),
    ("POST", "/apps", Reach::Capable(Capability::Create)),
    ("GET", "/apps/{name}", Reach::Everyone),
    ("PATCH", "/apps/{name}", Reach::Deployers),
    ("DELETE", "/apps/{name}", Reach::Capable(Capability::Delete)),
    ("POST", "/apps/{name}/commit", Reach::Deployers),
    ("GET", "/apps/{name}/config", Reach::Deployers),
    ("GET", "/apps/{name}/workers", Reach::Everyone),
    ("GET", "/apps/{name}/logs", Reach::Everyone),
    ("GET", "/apps/{name}/deploys", Reach::Everyone),
    ("GET", "/apps/{name}/metrics", Reach::Everyone),
    (
        "POST",
        "/apps/{name}/d1/{database}/query",
        Reach::Capable(Capability::Operator),
    ),
    (
        "GET",
        "/apps/{name}/d1/{database}/migrations",
        Reach::Capable(Capability::Operator),
    ),
    (
        "POST",
        "/apps/{name}/durable-objects/{class}/export",
        Reach::Capable(Capability::Operator),
    ),
    (
        "POST",
        "/apps/{name}/durable-objects/discard",
        Reach::Capable(Capability::Operator),
    ),
    (
        "POST",
        "/apps/{name}/durable-objects/{class}/import",
        Reach::Capable(Capability::Operator),
    ),
    (
        "GET",
        "/apps/{name}/kv/{namespace}/keys/{key}",
        Reach::Capable(Capability::Operator),
    ),
    (
        "PUT",
        "/apps/{name}/kv/{namespace}/keys/{key}",
        Reach::Capable(Capability::Operator),
    ),
    (
        "DELETE",
        "/apps/{name}/kv/{namespace}/keys/{key}",
        Reach::Capable(Capability::Operator),
    ),
    (
        "GET",
        "/apps/{name}/kv/{namespace}/list",
        Reach::Capable(Capability::Operator),
    ),
    (
        "POST",
        "/apps/{name}/kv/{namespace}/bulk/get",
        Reach::Capable(Capability::Operator),
    ),
    (
        "POST",
        "/apps/{name}/kv/{namespace}/bulk/put",
        Reach::Capable(Capability::Operator),
    ),
    (
        "POST",
        "/apps/{name}/kv/{namespace}/bulk/delete",
        Reach::Capable(Capability::Operator),
    ),
    (
        "GET",
        "/apps/{name}/r2/{bucket}/objects/{key}",
        Reach::Capable(Capability::Operator),
    ),
    (
        "HEAD",
        "/apps/{name}/r2/{bucket}/objects/{key}",
        Reach::Capable(Capability::Operator),
    ),
    (
        "PUT",
        "/apps/{name}/r2/{bucket}/objects/{key}",
        Reach::Capable(Capability::Operator),
    ),
    (
        "DELETE",
        "/apps/{name}/r2/{bucket}/objects/{key}",
        Reach::Capable(Capability::Operator),
    ),
    (
        "GET",
        "/apps/{name}/r2/{bucket}/list",
        Reach::Capable(Capability::Operator),
    ),
    (
        "POST",
        "/apps/{name}/r2/{bucket}/multi-delete",
        Reach::Capable(Capability::Operator),
    ),
    (
        "POST",
        "/apps/{name}/storage-credentials/rotate",
        Reach::Admins,
    ),
    ("POST", "/artifacts", Reach::Deployers),
    ("PUT", "/artifacts/assets/{sha256}", Reach::Deployers),
    ("POST", "/artifacts/assets/missing", Reach::Deployers),
    ("GET", "/state/stacks", Reach::Deployers),
    ("DELETE", "/state/stacks/{stack}", Reach::Deployers),
    ("GET", "/state/stacks/{stack}/stages", Reach::Deployers),
    (
        "GET",
        "/state/stacks/{stack}/stages/{stage}/resources",
        Reach::Deployers,
    ),
    (
        "GET",
        "/state/stacks/{stack}/stages/{stage}/resources/{fqn}",
        Reach::Deployers,
    ),
    (
        "PUT",
        "/state/stacks/{stack}/stages/{stage}/resources/{fqn}",
        Reach::Deployers,
    ),
    (
        "DELETE",
        "/state/stacks/{stack}/stages/{stage}/resources/{fqn}",
        Reach::Deployers,
    ),
    (
        "GET",
        "/state/stacks/{stack}/stages/{stage}/replaced-resources",
        Reach::Deployers,
    ),
    (
        "GET",
        "/state/stacks/{stack}/stages/{stage}/output",
        Reach::Deployers,
    ),
    (
        "PUT",
        "/state/stacks/{stack}/stages/{stage}/output",
        Reach::Deployers,
    ),
    (
        "POST",
        "/state/stacks/{stack}/stages/{stage}/lease",
        Reach::Deployers,
    ),
    (
        "PUT",
        "/state/stacks/{stack}/stages/{stage}/lease",
        Reach::Deployers,
    ),
    (
        "DELETE",
        "/state/stacks/{stack}/stages/{stage}/lease",
        Reach::Deployers,
    ),
    // Only under the stage's live Stack lease, inside the Scope (ADR 0017).
    (
        "GET",
        "/state/stacks/{stack}/stages/{stage}/digest-key",
        Reach::Deployers,
    ),
    ("POST", "/api-tokens", Reach::Admins),
    ("GET", "/api-tokens", Reach::Admins),
    ("DELETE", "/api-tokens/{id}", Reach::Admins),
];

/// Who reaches `method` on the route `path` matched.
pub fn reach(method: &str, path: &str) -> Reach {
    ROUTES
        .iter()
        .find(|(listed, route, _)| *listed == method && *route == path)
        .map_or(Reach::Admins, |(_, _, reach)| *reach)
}

/// Refuses `principal` the request `method` on the route template
/// `matched`, or on no route at all when `None`. Fails closed: a route
/// missing from [`ROUTES`], or an unmatched path, is an admin's alone, and
/// an observer never gets past a read whatever the table says.
pub fn authorize(principal: &Principal, method: &str, matched: Option<&str>) -> Result<(), Error> {
    if matches!(principal, Principal::Admin) {
        return Ok(());
    }
    let Some(path) = matched else {
        return Err(Error::NotFound("no such route".to_string()));
    };
    if matches!(principal, Principal::Observer) && method != "GET" {
        return Err(Error::Forbidden(
            "an observer token may only read".to_string(),
        ));
    }
    principal.permits(reach(method, path))
}

/// One API token as stored: its hash, never its value.
#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct Grant {
    id: String,
    /// The hex SHA-256 of the whole token.
    sha256: String,
    name: String,
    role: Role,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    scope: Option<Scope>,
    created_at: u64,
    /// Unix milliseconds after which it no longer authenticates.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    expires_at: Option<u64>,
}

impl Grant {
    /// Whom the token authenticates as; a deploy token stored without a
    /// Scope, which a create refuses, authenticates as no one.
    fn principal(&self) -> Option<Principal> {
        match (self.role, &self.scope) {
            (Role::Admin, _) => Some(Principal::Admin),
            (Role::Observer, _) => Some(Principal::Observer),
            (Role::Deploy, Some(scope)) => Some(Principal::Deploy(Arc::new(scope.clone()))),
            (Role::Deploy, None) => None,
        }
    }

    fn expired(&self, now: u64) -> bool {
        self.expires_at.is_some_and(|expires| expires <= now)
    }
}

#[derive(Default, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct Document {
    tokens: Vec<Grant>,
}

/// `POST /api-tokens`'s body.
#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct NewToken {
    pub name: String,
    pub role: Role,
    #[serde(default)]
    pub scope: Option<Scope>,
    #[serde(default)]
    pub expires_at: Option<u64>,
}

impl NewToken {
    fn validate(&self, now: u64) -> Result<(), String> {
        let named = !self.name.is_empty()
            && self.name.len() <= MAX_NAME_BYTES
            && (self.name.bytes())
                .all(|byte| byte.is_ascii_alphanumeric() || b"._-".contains(&byte));
        if !named {
            return Err(format!(
                "name: use 1 to {MAX_NAME_BYTES} letters, digits, `.`, `_` or `-`"
            ));
        }
        match (self.role, &self.scope) {
            (Role::Deploy, None) => return Err("scope: a deploy token needs one".to_string()),
            (Role::Deploy, Some(scope)) => scope.validate()?,
            (_, Some(_)) => return Err("scope: only a deploy token has one".to_string()),
            (_, None) => {}
        }
        if self.expires_at.is_some_and(|expires| expires <= now) {
            return Err("expiresAt: already past".to_string());
        }
        Ok(())
    }
}

/// An API token as minted, the only time its value is seen.
#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Minted {
    pub token: String,
    #[serde(flatten)]
    pub view: TokenView,
}

/// An API token as `GET /api-tokens` lists it, never with its hash.
#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct TokenView {
    pub id: String,
    pub name: String,
    pub role: Role,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub scope: Option<Scope>,
    pub created_at: u64,
    pub expires_at: Option<u64>,
    /// When it last authenticated, in Unix milliseconds, since organismd
    /// started; kept in memory only, so authenticating never writes.
    pub last_used_at: Option<u64>,
}

/// The tokens organismd authenticates from, as last read or written.
struct Held {
    grants: HashMap<String, Grant>,
    /// The document's version, for the next conditional write; `None`
    /// before the first.
    version: Option<UpdateVersion>,
    /// Whether a write may have changed the document since: set while one is
    /// unsettled, and left set when it was abandoned or its outcome is
    /// unknown, so the next write reads the document again first.
    stale: bool,
    last_used: HashMap<String, u64>,
    /// What revoking each token that has authenticated cancels.
    revocations: HashMap<String, CancellationToken>,
}

/// The Organism's API tokens. organismd is the only writer of their
/// document, so it authenticates from memory and writes conditionally.
pub struct ApiTokens {
    bucket: Bucket,
    /// `ORGANISM_API_TOKEN` from organismd's environment, a break-glass
    /// admin token, when set.
    admin: Option<String>,
    held: Mutex<Held>,
    /// Serializes writes, so each starts from the version the last left.
    writing: tokio::sync::Mutex<()>,
}

impl ApiTokens {
    /// Reads the stored tokens; a document that can't be read refuses the
    /// start rather than serving with some tokens missing.
    pub async fn load(bucket: Bucket, admin: Option<String>) -> anyhow::Result<Self> {
        let Stored {
            grants, version, ..
        } = read(&bucket).await?;
        Ok(Self {
            bucket,
            admin,
            held: Mutex::new(Held {
                grants,
                version,
                stale: false,
                last_used: HashMap::new(),
                revocations: HashMap::new(),
            }),
            writing: tokio::sync::Mutex::new(()),
        })
    }

    /// The principal `bearer` authenticates as and how long that lasts, or
    /// `None` for a missing, malformed, unknown, revoked or expired token.
    pub fn authenticate(&self, bearer: &str) -> Option<(Principal, Validity)> {
        if (self.admin.as_deref())
            .is_some_and(|admin| same_secret(bearer.as_bytes(), admin.as_bytes()))
        {
            return Some((Principal::Admin, Validity::default()));
        }
        let id = well_formed(bearer)?;
        let presented = sha256_hex(bearer.as_bytes());
        let now = now_ms();
        let mut held = self.held.lock().unwrap();
        let grant = held.grants.get(id)?;
        if !same_secret(grant.sha256.as_bytes(), presented.as_bytes()) || grant.expired(now) {
            return None;
        }
        let principal = grant.principal()?;
        let expires_at = grant.expires_at;
        held.last_used.insert(id.to_string(), now);
        let token = StoredToken {
            token: TokenRef {
                id: id.to_string(),
                expires_at,
            },
            revoked: held.revocations.entry(id.to_string()).or_default().clone(),
        };
        Some((principal, Validity(Some(token))))
    }

    /// Whether token `id` is stored, expired or not.
    pub fn holds(&self, id: &str) -> bool {
        self.held.lock().unwrap().grants.contains_key(id)
    }

    /// Every stored token, by name.
    pub fn list(&self) -> Vec<TokenView> {
        let held = self.held.lock().unwrap();
        let mut views: Vec<TokenView> = (held.grants.values())
            .map(|grant| view(grant, held.last_used.get(&grant.id).copied()))
            .collect();
        views.sort_by(|a, b| (&a.name, &a.id).cmp(&(&b.name, &b.id)));
        views
    }

    /// Mints a token for a request whose access is `caller`; it
    /// authenticates once its write has landed.
    pub async fn create(&self, request: NewToken, caller: &Validity) -> Result<Minted, Error> {
        let now = now_ms();
        request.validate(now).map_err(Error::Invalid)?;
        let id = hex(&random::<ID_BYTES>().map_err(Error::Internal)?);
        let secret = BASE64URL.encode(random::<SECRET_BYTES>().map_err(Error::Internal)?);
        let token = format!("{PREFIX}{id}.{secret}");
        let grant = Grant {
            id: id.clone(),
            sha256: sha256_hex(token.as_bytes()),
            name: request.name,
            role: request.role,
            scope: request.scope,
            created_at: now,
            expires_at: request.expires_at,
        };
        let minted = Minted {
            token,
            view: view(&grant, None),
        };
        // Never replace another token, whatever its role, should the random
        // id repeat one.
        let written = self
            .write(caller, |grants| match grants.contains_key(&id) {
                true => false,
                false => grants.insert(id.clone(), grant.clone()).is_none(),
            })
            .await?;
        if !written {
            return Err(Error::Conflict(format!(
                "API token id {id} is taken; mint again"
            )));
        }
        Ok(minted)
    }

    /// Revokes token `id` for a request whose access is `caller`; once this
    /// returns it no longer authenticates, and what waits on its
    /// [`Validity`] ends. The Stack leases it took are left to
    /// [`crate::state::Stacks::end_leases`].
    pub async fn revoke(&self, id: &str, caller: &Validity) -> Result<(), Error> {
        let removed = self
            .write(caller, |grants| grants.remove(id).is_some())
            .await?;
        if !removed {
            return Err(Error::NotFound(format!("API token {id} does not exist")));
        }
        Ok(())
    }

    /// Applies `change` to the stored tokens and writes them conditionally
    /// on the version last read or written, then takes them up. `change`
    /// answers whether it changed anything; nothing is written otherwise.
    /// Refused once `caller` has ended: a revocation cancels it before the
    /// next write starts. A write that failed may have landed all the same,
    /// so the document is read again and taken up, and `change` applied to it
    /// unless it is there.
    async fn write(
        &self,
        caller: &Validity,
        change: impl Fn(&mut HashMap<String, Grant>) -> bool,
    ) -> Result<bool, Error> {
        let _writing = self.writing.lock().await;
        if self.held.lock().unwrap().stale {
            self.reread().await.map_err(Error::Internal)?;
        }
        let mut attempt = 1;
        loop {
            caller.check()?;
            let (mut grants, version) = {
                let held = self.held.lock().unwrap();
                (held.grants.clone(), held.version.clone())
            };
            if !change(&mut grants) {
                return Ok(false);
            }
            let bytes = document(&grants).map_err(Error::Internal)?;
            let mode = match version {
                Some(version) => PutMode::Update(version),
                None => PutMode::Create,
            };
            self.held.lock().unwrap().stale = true;
            let written = self
                .bucket
                .put_conditional(&Path::from(DOCUMENT), bytes.clone(), mode)
                .await;
            let error = match written {
                Ok(version) => {
                    self.take_up(grants, Some(version));
                    return Ok(true);
                }
                Err(error) => error.context(format!("write the API tokens at {DOCUMENT}")),
            };
            let Ok(stored) = self.reread().await else {
                return Err(Error::Internal(error));
            };
            if stored.is_some_and(|stored| stored == bytes) {
                return Ok(true);
            }
            if attempt == WRITE_ATTEMPTS {
                return Err(Error::Internal(error));
            }
            attempt += 1;
        }
    }

    /// Reads the document again, takes it up, and answers its bytes.
    async fn reread(&self) -> anyhow::Result<Option<bytes::Bytes>> {
        let stored = read(&self.bucket).await?;
        self.take_up(stored.grants, stored.version);
        Ok(stored.bytes)
    }

    /// Authenticates from `grants`, as stored at `version`, from now on, and
    /// cancels what waits on a token no longer among them.
    fn take_up(&self, grants: HashMap<String, Grant>, version: Option<UpdateVersion>) {
        let mut held = self.held.lock().unwrap();
        held.grants = grants;
        held.version = version;
        held.stale = false;
        let Held {
            grants,
            last_used,
            revocations,
            ..
        } = &mut *held;
        last_used.retain(|id, _| grants.contains_key(id));
        revocations.retain(|id, revoked| {
            let kept = grants.contains_key(id);
            if !kept {
                revoked.cancel();
            }
            kept
        });
    }
}

/// The document as stored, with its bytes and version when there is one.
struct Stored {
    grants: HashMap<String, Grant>,
    version: Option<UpdateVersion>,
    bytes: Option<bytes::Bytes>,
}

async fn read(bucket: &Bucket) -> anyhow::Result<Stored> {
    let context = || format!("read the API tokens at {DOCUMENT}");
    let stored = bucket
        .get_versioned(&Path::from(DOCUMENT))
        .await
        .with_context(context)?;
    let Some((bytes, version)) = stored else {
        return Ok(Stored {
            grants: HashMap::new(),
            version: None,
            bytes: None,
        });
    };
    let document: Document = serde_json::from_slice(&bytes).with_context(context)?;
    Ok(Stored {
        grants: (document.tokens.into_iter())
            .map(|grant| (grant.id.clone(), grant))
            .collect(),
        version: Some(version),
        bytes: Some(bytes),
    })
}

/// The bytes `grants` are stored as.
fn document(grants: &HashMap<String, Grant>) -> anyhow::Result<Vec<u8>> {
    let mut tokens: Vec<Grant> = grants.values().cloned().collect();
    tokens.sort_by(|a, b| a.id.cmp(&b.id));
    Ok(serde_json::to_vec_pretty(&Document { tokens })?)
}

fn view(grant: &Grant, last_used_at: Option<u64>) -> TokenView {
    TokenView {
        id: grant.id.clone(),
        name: grant.name.clone(),
        role: grant.role,
        scope: grant.scope.clone(),
        created_at: grant.created_at,
        expires_at: grant.expires_at,
        last_used_at,
    }
}

/// The id of `token` when it has an API token's shape,
/// `organism-api.<16 hex>.<43 base64url>`, checked before any lookup.
fn well_formed(token: &str) -> Option<&str> {
    let (id, secret) = token.strip_prefix(PREFIX)?.split_once('.')?;
    let hex_id = id.len() == ID_BYTES * 2
        && id
            .bytes()
            .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte));
    let random = BASE64URL
        .decode(secret)
        .is_ok_and(|bytes| bytes.len() == SECRET_BYTES);
    (hex_id && random).then_some(id)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn scope(stages: &[&str]) -> Scope {
        Scope {
            stack: "Shop".to_string(),
            stages: stages.iter().map(|stage| stage.to_string()).collect(),
            apps: None,
            allow: BTreeSet::new(),
        }
    }

    fn managed(stack: &str, stage: &str) -> ManagedBy {
        ManagedBy {
            stack: stack.to_string(),
            stage: stage.to_string(),
        }
    }

    #[test]
    fn stages_match_exactly_or_by_a_trailing_prefix() {
        let scope = scope(&["prod", "pr-*"]);
        assert!(scope.has_stage("prod"));
        assert!(scope.has_stage("pr-12"));
        assert!(scope.has_stage("pr-"));
        assert!(!scope.has_stage("production"));
        assert!(!scope.has_stage("dev"));
        assert!(!scope.has_stage("pr"));
        assert!(self::scope(&["*"]).has_stage("anything"));
    }

    #[test]
    fn a_scope_covers_only_its_own_stacks_stages() {
        let scope = scope(&["prod"]);
        assert!(scope.covers(&managed("Shop", "prod")));
        assert!(!scope.covers(&managed("Shop", "dev")));
        assert!(!scope.covers(&managed("Other", "prod")));
        assert!(reach_app(Some(&scope), "shop", Some(&managed("Shop", "prod"))).is_ok());
        assert!(matches!(
            reach_app(Some(&scope), "shop", Some(&managed("Other", "prod"))),
            Err(Error::Forbidden(_))
        ));
        // An App no stack manages is an admin's alone.
        assert!(matches!(
            reach_app(Some(&scope), "shop", None),
            Err(Error::Forbidden(_))
        ));
        assert!(reach_app(None, "shop", None).is_ok());
        assert!(reach_stage(Some(&scope), "Shop", "prod").is_ok());
        assert!(reach_stage(Some(&scope), "Shop", "dev").is_err());
        assert!(reach_stage(Some(&scope), "Other", "prod").is_err());
    }

    #[test]
    fn patterns_take_a_star_only_at_their_end() {
        assert!(scope(&["prod", "pr-*", "*"]).validate().is_ok());
        assert!(scope(&["p*d"]).validate().is_err());
        assert!(scope(&["**"]).validate().is_err());
        assert!(scope(&[""]).validate().is_err());
        assert!(scope(&[]).validate().is_err());
        let wildcard_stack = Scope {
            stack: "Sh*".to_string(),
            ..scope(&["prod"])
        };
        assert!(wildcard_stack.validate().is_err());
        let apps = Scope {
            apps: Some(vec!["shop-*".to_string()]),
            ..scope(&["prod"])
        };
        assert!(apps.validate().is_ok());
        assert!(apps.takes_name("shop-pr-1"));
        assert!(!apps.takes_name("other"));
        assert!(scope(&["prod"]).takes_name("anything"));
    }

    #[test]
    fn capabilities_are_off_unless_allowed() {
        let plain = Principal::Deploy(Arc::new(scope(&["prod"])));
        assert!(plain.permits(Reach::Deployers).is_ok());
        assert!(plain.permits(Reach::Everyone).is_ok());
        for capability in [Capability::Create, Capability::Delete, Capability::Operator] {
            assert!(plain.permits(Reach::Capable(capability)).is_err());
        }
        assert!(plain.permits(Reach::Observers).is_err());
        assert!(plain.permits(Reach::Admins).is_err());
        let creating = Principal::Deploy(Arc::new(Scope {
            allow: BTreeSet::from([Capability::Create]),
            ..scope(&["prod"])
        }));
        assert!(creating.permits(Reach::Capable(Capability::Create)).is_ok());
        assert!(
            creating
                .permits(Reach::Capable(Capability::Delete))
                .is_err()
        );
        assert!(Principal::Observer.permits(Reach::Observers).is_ok());
        assert!(Principal::Observer.permits(Reach::Deployers).is_err());
        assert!(Principal::Admin.permits(Reach::Admins).is_ok());
    }

    #[test]
    fn a_scope_refuses_unknown_fields() {
        let parsed = serde_json::from_value::<Scope>(serde_json::json!({
            "stack": "Shop", "stages": ["prod"], "hostnames": ["shop.example.com"],
        }));
        assert!(parsed.is_err());
    }

    #[test]
    fn only_an_api_tokens_shape_is_looked_up() {
        let secret = BASE64URL.encode([7; SECRET_BYTES]);
        let token = format!("{PREFIX}0123456789abcdef.{secret}");
        assert_eq!(well_formed(&token), Some("0123456789abcdef"));
        // An App token's shape is never an API token.
        assert_eq!(well_formed(&format!("0123456789abcdef.{secret}")), None);
        assert_eq!(
            well_formed(&format!("{PREFIX}0123456789ABCDEF.{secret}")),
            None
        );
        assert_eq!(
            well_formed(&format!("{PREFIX}0123456789abcde.{secret}")),
            None
        );
        assert_eq!(
            well_formed(&format!("{PREFIX}0123456789abcdef.short")),
            None
        );
        assert_eq!(well_formed(PREFIX), None);
    }

    #[test]
    fn new_tokens_pair_roles_and_scopes() {
        let now = 1_000;
        let deploy = |scope: Option<Scope>| NewToken {
            name: "shop-ci".to_string(),
            role: Role::Deploy,
            scope,
            expires_at: None,
        };
        assert!(deploy(Some(scope(&["prod"]))).validate(now).is_ok());
        assert!(deploy(None).validate(now).is_err());
        assert!(deploy(Some(scope(&["p*d"]))).validate(now).is_err());
        let observer = NewToken {
            name: "console".to_string(),
            role: Role::Observer,
            scope: Some(scope(&["prod"])),
            expires_at: None,
        };
        assert!(observer.validate(now).is_err());
        let expired = NewToken {
            scope: None,
            expires_at: Some(now),
            ..observer
        };
        assert!(expired.validate(now).is_err());
        let renamed = NewToken {
            name: "has space".to_string(),
            expires_at: Some(now + 1),
            ..expired
        };
        assert!(renamed.validate(now).is_err());
    }

    #[test]
    fn expiry_ends_authentication() {
        let grant = Grant {
            id: "0123456789abcdef".to_string(),
            sha256: String::new(),
            name: "ci".to_string(),
            role: Role::Observer,
            scope: None,
            created_at: 0,
            expires_at: Some(10),
        };
        assert!(!grant.expired(9));
        assert!(grant.expired(10));
        assert!(
            !Grant {
                expires_at: None,
                ..grant
            }
            .expired(u64::MAX)
        );
    }

    /// Review finding: authorization must fail closed for anything the
    /// table doesn't name, and an observer must never write.
    #[test]
    fn authorization_fails_closed() {
        let deploy = Principal::Deploy(Arc::new(scope(&["prod"])));
        for principal in [&deploy, &Principal::Observer] {
            // An unmatched path, a method the table doesn't list for a
            // route, and HEAD are all refused.
            assert!(matches!(
                authorize(principal, "GET", None),
                Err(Error::NotFound(_))
            ));
            assert!(authorize(principal, "POST", Some("/status")).is_err());
            assert!(authorize(principal, "HEAD", Some("/status")).is_err());
            for route in [
                "/api-tokens",
                "/apps/{name}/tokens",
                "/apps/{name}/storage-credentials/rotate",
            ] {
                assert!(
                    authorize(principal, "POST", Some(route)).is_err(),
                    "{route}"
                );
            }
            assert!(authorize(principal, "GET", Some("/api-tokens")).is_err());
            assert!(authorize(principal, "DELETE", Some("/api-tokens/{id}")).is_err());
            assert!(authorize(principal, "DELETE", Some("/apps/{name}/tokens/{id}")).is_err());
        }
        // An observer reaches no write, even one deploy tokens may make.
        for (method, route, reach) in ROUTES {
            let observed = authorize(&Principal::Observer, method, Some(route));
            if *method != "GET" {
                assert!(observed.is_err(), "observer {method} {route}");
            }
            if *reach == Reach::Admins {
                assert!(
                    authorize(&deploy, method, Some(route)).is_err(),
                    "{method} {route}"
                );
            }
        }
        assert!(authorize(&Principal::Admin, "POST", Some("/api-tokens")).is_ok());
        assert!(authorize(&Principal::Admin, "GET", None).is_ok());
    }

    #[test]
    fn unlisted_routes_are_admins_alone() {
        assert_eq!(reach("GET", "/status"), Reach::Everyone);
        assert_eq!(reach("POST", "/status"), Reach::Admins);
        assert_eq!(reach("GET", "/no/such/route"), Reach::Admins);
    }

    /// Every `.route("…")` the API's routers declare has an entry in
    /// [`ROUTES`], and every entry names a declared route, so a new route
    /// can't ship without deciding who reaches it.
    #[test]
    fn every_route_is_in_the_table() {
        let sources = [
            include_str!("api.rs"),
            include_str!("api/state.rs"),
            include_str!("api/tokens.rs"),
        ];
        let declared: BTreeSet<&str> = sources
            .iter()
            .flat_map(|source| source.split(".route(").skip(1))
            .filter_map(|rest| rest.trim_start().strip_prefix('"')?.split('"').next())
            .collect();
        assert!(declared.len() > 20, "{declared:?}");
        let listed: BTreeSet<&str> = ROUTES.iter().map(|(_, path, _)| *path).collect();
        assert_eq!(declared, listed);
    }
}
