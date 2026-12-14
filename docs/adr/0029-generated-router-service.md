---
status: accepted
supersedes: 0012
---

# The router is a generated service in the App Config

Every App's public socket targets `__organism-router`, a Worker service organismd emits in the App Config ([ADR 0027](0027-commit-rolls-the-app-config.md)). This supersedes the mechanism of [ADR 0012](0012-worker-services-through-a-router.md): the Commit no longer deploys an `organism-router` script, fans crons out through the router, or uses `__OrganismScheduled` or `router: true`; any remaining legacy names are reserved or refused. 0012's Worker Service concept (a Tailscale Service per exposed Worker, named by its script) is unchanged. [ADR 0022](0022-worker-access-policies.md) is amended: the router is where the Access gate runs.

The router is organismd's own code, embedded in the binary and configured through bindings (`ROUTES`, `ACCESS`, `MAX_REQUEST_BODY_BYTES`), plus one service binding per Worker. It is not a Worker of the Commit: it has no Artifact, log tag or Worker view. Routes come from the Commit's Worker exposure and `defaultScript`:

1. an exact public hostname names its Worker;
2. else the Host's first label matching a Worker Service names it;
3. else `defaultScript`.

After choosing the destination, the router evaluates that Worker's compiled Access IR and fails closed. A missing or invalid IR never opens a gated Worker's route. It also enforces `limits.maxRequestBodyBytes` ([ADR 0026](0026-per-app-memory-limits-through-cgroups.md)). A Worker with assets is reached through its workerd Assets service, so Access gates asset responses too. The single-Worker App gets the same router, so there is no ungated path.

## Considered Options

- **Keep a router script as a Worker of the Commit.** Needs per-Worker deploy ordering that Commits no longer have, and a reserved script name.
- **Route in each Worker's Entry wrapper.** Every Worker's code would carry routing, and a route change would change its Artifact.
- **Put routing in organismd.** Puts the daemon in the request path, which [ADR 0010](0010-services-proxy-to-one-node.md) avoids.

## Consequences

- `__organism-router` is a reserved name in organismd's own service prefix; no App Worker can use it.
- Without a router script, no cron fan-out exists: the bundled Cron service calls each declaring Worker's `scheduled()` directly.
- A policy-only change edits the Commit's IR, so it produces a new App Config and a Roll. Version changes only with the Config's content.
- Workerd preserves a Worker-owned WebSocket upgrade through the router, so celld's caveat is gone (see ADR 0022).
