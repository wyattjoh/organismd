---
paths:
  - "src/secrets.rs"
  - "src/celld.rs"
  - "src/supervisor/commit.rs"
  - "packages/alchemy/src/runtime.ts"
  - "packages/alchemy/src/commit.ts"
  - "packages/alchemy/test/stack/secrets.test.ts"
---

# Secrets

Keep broker credentials out of celld and content-addressed Artifacts; preserve the App-token and revocation lifecycle. See [Alchemy](alchemy.md) for Entry-wrapper behavior.

`src/secrets.rs` is the secret broker (ADR 0005), enabled by `secrets.listen` in the config (a loopback address; keep its port fixed, since the URL rides in Deployments) together with an age X25519 identity (`AGE-SECRET-KEY-1…`) in `ORGANISM_SECRETS_IDENTITY`; `secrets.listen` without a valid identity refuses startup, and without `secrets.listen` the secret routes answer 409. Every celld process (Node, `celld deploy`, operator command) starts from a cleared environment plus `celld::INHERITED_ENV` (`PATH`, `HOME`, `TMPDIR`, TLS certificate paths) and what organismd sets explicitly, so neither the identity, `ORGANISM_API_TOKEN`, nor any other daemon credential reaches one. An App's secret set is one age file at `_organism/secrets/<app>/<created>/secrets.age` (names and values both encrypted), where `created` is the Registry incarnation; writes use If-Match/If-None-Match, and a refused write restores a fresh encrypted copy of the previous set under the broker lock before replying, so even a write forwarded before its successor cannot become visible. Before any replacement's encrypted PUT, persist an age-encrypted snapshot of the previous set as a pending conditional intent at `_organism/secrets/<app>/<created>/intent.json`; only mark it complete after the PUT confirms. If a write is refused, repair the ciphertext and complete the intent before answering 409. If storage refuses the repair, answer 500 instead; token fetches and later replacements (including after restart) retry the pending intent before reading or writing secrets. A cancelled handler or daemon crash cannot lose the prior set: a late forwarded PUT is fenced by the repair's new ETag. Pre-upgrade files at `_organism/secrets/<app>/secrets.age` remain readable until the first new set or deletion; deletion durably marks `_organism/secrets-retired/<app>` before removing the App's secret directory so a late legacy write cannot be read after name reuse. Its App tokens are kept as SHA-256 hashes in `_organism/secrets/<app>/tokens.json`. Every change, and every fetch (token check and secrets read together), runs under that App's own broker lock (no App waits on another's) after checking the App is live; a leased secret replacement also checks the lease and its App's managers before and after the lock and fences its conditional write, so a fetch never mixes a revoked token or an old incarnation's token with newer secrets; and App delete removes `_organism/secrets/<app>/` under that lock after the Prefix and before the Registry record, so no change lands after it and an interrupted delete finishes from its tombstone. On the API (Unix socket and TCP):

| Route                              | Body and answer                                                                                                  |
| ---------------------------------- | ---------------------------------------------------------------------------------------------------------------- |
| `PUT /apps/{name}/secrets`         | `{"NAME": "value", …}` replaces the whole set (names `[A-Za-z_][A-Za-z0-9_]*`, at most 256); 200 `{"app", "names"}` |
| `POST /apps/{name}/tokens`         | 201 `{"id", "token", "url"}`; the token's value is never shown again                                             |
| `DELETE /apps/{name}/tokens/{id}`  | 204, or 404 for an unknown id; the token fetches nothing from then on                                             |
| `POST /apps/{name}/tokens/cleanup` | under the Commit lock, converges on the Deployment celld serves, then revokes the managed tokens it doesn't carry; 200 `{"revoked": n}` |

The secrets endpoint is the only route on the broker's own listener, which Nodes' Workers (the Entry wrapper) call over loopback: `GET /apps/{name}/secrets` with `Authorization: Bearer <App token>` answers 200 `{"secrets": {"NAME": "value", …}}` (`{}` before any set) with `Cache-Control: no-store`. A fetch gives up with a 500 after 5 s, its lock wait included; a bearer not shaped like an issued token (`<16 hex>.<43 base64url>`) is refused before any lock or read. A missing, malformed, revoked, or other App's token, or an App that doesn't exist or is being deleted, all get the same 401 `{"error"}` with `WWW-Authenticate: Bearer`; a token only ever unlocks the App named in the path it was issued for. `url` in the issue response is that endpoint's URL for the App.
