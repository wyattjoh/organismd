---
status: accepted
---

# Authorize the TCP API with stored tokens scoped to a stack

The TCP API took one bearer token from organismd's environment, and every App repo's CI held it, so a compromised build of one repo could Commit into, read the Brokered secrets and State of, or delete any other App. So organismd now keeps API tokens of its own, each with a role, stored as SHA-256 hashes in `_organism/api-tokens.json` (one document, written conditionally) and minted with `organismctl token create` over the Unix socket. An `admin` token reaches every route, as the old token did. An `observer` token reads status, events and Apps' views and Workers, for the console. A `deploy` token carries a Scope: one Alchemy stack, the stages it may deploy (exact names or a trailing-`*` prefix), and optionally the App names a create may take and the capabilities `create`, `delete` and `operator`, each off unless listed. It reaches only Apps whose `managedBy` is one of its stack's stages, those stages' State and Stack leases, and content-addressed Artifacts; every other request gets 403. On every route that takes a Stack lease a deploy token must present one of its Scope, so the existing `managedBy` check binds the App to the Scope under the incarnation the request checked, and an App without `managedBy` is reachable only by an admin. Routes a deploy token reaches unleased (reading an App, its config or Workers, an operator command, a token cleanup) check the Scope against the App entry they act on. A takeover by a deploy token is limited to Apps already in its Scope; an admin moves an App between stacks. A leased change to an App without `managedBy` is refused for an admin too, except a takeover with `adopt`, so what a stack's State records never decides alone which App a deploy changes. The Alchemy provider also checks an App's owner before it deletes the App or Commits to a recorded one. A change without a lease, as organismctl sends, is unaffected. Every route has an entry in one table of who reaches it, and a route without one is an admin's alone. `ORGANISM_API_TOKEN` in the daemon's environment remains an optional admin token for recovery, and the Unix socket remains admin. A token may carry an expiry; none is set by default. A stored token's identity and expiry travel with each request it authenticates, so revoking it, or its expiry, also ends the event and log streams it has open; the break-glass token and the socket have no stored identity, and their streams go on.

## Considered Options

- **Scope by App name.** Simple to read, but one stack and stage owns an App per Component, preview stages create Apps no one can name ahead, and the Registry already binds each App to the stack and stage that created it.
- **Tokens in the config or environment.** Adding or revoking one would need a restart, and a new Bucket-lease holder wouldn't have them.
- **One object per token.** Few tokens exist, and one document gives a simple compare-and-swap, as an App's `tokens.json` does.
- **Tailnet identity (Tailscale WhoIs) instead of tokens.** Every repo's CI joins as the same tagged identity, so it can't tell repos apart, and the API must also work without Tailscale.
- **Forgejo OIDC workload identity.** Would avoid stored secrets, but ties organismd to one forge's token issuer; kept as a later option layered on the same Scope.
- **A slow password hash.** The tokens are 256 random bits, so SHA-256 is enough, as for App tokens.
- **Recording the staging Scope per Artifact.** Would stop a deploy token Committing another stack's Artifact, at the cost of deduplication across stacks, for code and plain config only.

## Consequences

- A stack whose App predates leased creates, and so has no `managedBy`, must be deployed once by an admin with `alchemy deploy --adopt` before it can be changed or destroyed through Alchemy again. This applies to a stack that keeps its state in `Organism.state()`: one that keeps it elsewhere presents no Stack lease, so no stack ever manages its Apps and an admin deploys it as before, without `--adopt`.
- A compromised repo reaches only its own stack's Apps, State and leases. It can still take free names in the Organism-wide namespaces (App names, unless its Scope lists them, and Worker Services), and exhaust the memory budget its Apps may claim.
- A Commit by a deploy token may still claim any free public hostname under the Organism's domains. An allowlist of hostnames per Scope is deferred to PRO-480; until then this is a known residual.
- Artifacts stay global and content-addressed, so a deploy token that learns another stack's Artifact id can deploy that code into its own App. Artifacts carry no secrets or App tokens (ADR 0005).
- A deploy token's `GET /status` lists only its Scope's Apps and the Organism-wide facts a deploy reads; its `GET /events` is refused.
- Every route needs an entry in the authorization table, which a test checks against the routers.
- organismd refuses to start when it can't read `_organism/api-tokens.json`.
- The console App holds an observer token, so a compromise of it no longer yields admin. Its deploy takes that token apart from the deploying credential (an observer can't take a Stack lease, and a deploy token can't read `/events`), and is refused when it is unset or the same.
- When a token was last used is kept in memory only, so authenticating never writes to the bucket.
