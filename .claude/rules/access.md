---
paths:
  - "src/access.rs"
  - "src/api.rs"
  - "src/api/**"
  - "src/client/tokens.rs"
  - "tests/api_scopes.rs"
---

# Access

Keep every API route behind an explicit decision about who reaches it, and keep a deploy token inside its Scope. Read ADR 0016 (`docs/adr/0016-scoped-api-tokens.md`) before changing roles, Scopes or what a route lets through.

`src/access.rs` owns API tokens and authorization. A request's `Principal` is `Admin`, `Observer` or `Deploy(Arc<Scope>)`: `api::local` inserts `Admin` for the Unix socket, and `api::remote` resolves the TCP bearer with `ApiTokens::authenticate` (the optional `ORGANISM_API_TOKEN` break-glass admin token from organismd's environment, else a stored token shaped `organism-api.<16 hex>.<43 base64url>`, looked up by id and compared with `token::same_secret` on its hex SHA-256; malformed, unknown, revoked or expired is 401 with `WWW-Authenticate: Bearer`). `api::router` wraps every route in `authorize`, which calls `access::authorize(principal, method, MatchedPath)`; it fails closed: a non-admin gets 404 for an unmatched path, an observer only `GET`, and anything else what `access::ROUTES` says (`Reach::Everyone`, `Observers`, `Deployers`, `Capable(Capability)`, `Admins`), a route missing from it being an admin's alone. A refused principal gets 403 (`supervisor::Error::Forbidden`) naming the token's Scope, never another App's owner.

- **Adding a route.** List it in `ROUTES` with the narrowest `Reach`; `every_route_is_in_the_table` reads the `.route("…")` paths of `src/api.rs`, `src/api/state.rs`, `src/api/secrets.rs` and `src/api/tokens.rs` and fails until the table and the routers name the same paths.

  ```rust
  ("POST", "/apps/{name}/commit", Reach::Deployers),
  ```

- **Scope checks.** `Reach` only admits a deploy token; the route itself confines it. A route taking a Stack lease uses `Leased` (`src/api/state.rs`), which refuses (403) a deploy token presenting no lease or one outside its Scope and marks the `Claim` with the Scope (`Claim::scoped`), so `Claim::check_for` refuses an App no stack manages or another Scope's, and `Claim::check_takeover` limits `adopt` to Apps already in the Scope. A route without a lease checks `access::reach_app(scope, app, entry.managed_by)` under the `apps` lock against the entry it acts on (`Supervisor::get_for`, `operator`, `committed_config`, `committed_workers`, `clean_up_tokens`, the last also rechecking the incarnation once it holds the Commit lock). Every `/state` route naming `{stage}` is checked by the `stage_in_scope` route layer; listings are filtered, and a whole-stack delete needs `stages` holding `*` and `delete`. Pass `api::scope_of(&principal)` (`None` for admins and observers) rather than the principal into `Supervisor`.
- **Logs.** `GET /apps/{name}/logs` is `Reach::Everyone`: an admin or observer follows any App's, and `Supervisor::logs_for` confines a deploy token through `reach_app`, so one outside its Scope (an App no stack manages included) gets 403 and an unknown App 404 (see [Daemon](daemon.md)). This exposes whatever a Worker prints: every `console.*` line of an App, a secret or token it logs included, is readable by every observer token and every deploy token whose Scope reaches the App, as well as admins, where before only the operator's journal held it. organismd keeps nothing else there that the journal held alone: it stores only the Node's own output, never its own `organism:` lines, and leaves celld's lines below INFO (and their continuation lines) to the journal, because an App's `RUST_LOG` can raise celld's HTTP and storage clients to DEBUG or TRACE (`log::Parser`, `tests/logs.rs`). At INFO and above celld 0.6.0 prints no storage key, App token, presigned URL or environment (its credential types have no `Debug`, its S3 requests are header-signed, and its errors name only the bucket URL and key); recheck that on every celld bump.
- **Status.** A deploy token's `GET /status` is `scoped_status`: `id`, `tailscale.{enabled,magicDnsSuffix}`, `public.{enabled,domains}`, `sandbox.mode`, `storageCredentials.mode` and the Apps its Scope covers; `GET /events` is refused to it.
- **Storage.** Tokens live in one document, `_organism/api-tokens.json` (`{"tokens": [{id, sha256, name, role, scope?, createdAt, expiresAt?}]}`, `deny_unknown_fields`), read by `ApiTokens::load` in `daemon::serve` after `registry.load` and before anything is served (a document that doesn't read refuses the start), written by `ApiTokens::write` conditionally on the version last read or written, through the fenced `Bucket`, and taken up in memory only once the write lands, so a revoked token fails its next request. `lastUsedAt` is in memory only; authenticating never writes.
- **Management.** `POST /api-tokens` (`{name, role, scope?, expiresAt?}`, 201 with the value once and `Cache-Control: no-store`), `GET /api-tokens` (never a hash) and `DELETE /api-tokens/{id}` are `Admins`; `organismctl token create|list|revoke` (`src/client/tokens.rs`) calls them over the socket. `create` prints the value alone on stdout and, for a deploy token, the Apps its Scope reaches and a warning for Apps no stack manages.

## Tests

Unit tests in `src/access.rs` cover glob matching, Scope validation, capabilities, the token shape, expiry and `authorization_fails_closed`. `tests/api_scopes.rs` runs a daemon with `DaemonConfig::api_token` (empty for no break-glass token) and a broker, mints tokens over the socket (`POST /api-tokens`), takes leases with them over TCP, and asserts through `Daemon::remote_request_with` that every App and State route answers 403 outside the Scope with nothing changed, including after a restart and for an App deleted and created again by another stack.
