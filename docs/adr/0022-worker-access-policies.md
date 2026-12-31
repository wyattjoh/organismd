---
status: accepted
---

# Gate a Worker's tailnet ingress after selecting the Worker

[ADR 0019](0019-app-workers-share-one-trust-boundary.md) makes the App the trust boundary. A connection grant permits reaching the App; it does not identify the Worker that will handle the request. Keep that model. Let a stack optionally narrow external access to individual Workers, without putting organismd in the request path or changing the meaning of API token scopes.

Compile the supported identity subset of the stock Worker `access` declaration and stack-local Access Policy and Group resources into the App's router Artifact. Resolve the destination first, then evaluate that Worker's policy before dispatch, including for the default Worker. A gated single-Worker App also gets a router. Only a matching allow policy admits the request: at least one include, no exclude, every require. An exclusion vetoes its own policy, not another matching policy. Refuse unsupported or unresolved declarations before deployment. No policy means existing ingress behavior. This is an external fetch policy: one Worker can still deliberately call or expose another inside its App.

For stock workerd the Commit carries the compiled V1 IR as the `policy` JSON string beside each Worker's Access summary; organismd checks it against the summary and builds the internal router service when generating the App Config. A missing or invalid IR never opens a gated Worker's route. The provenance requirements below still apply.

_Amended by [ADR 0029](0029-generated-router-service.md) (2026-12-14): the router that runs this gate is the generated `__organism-router` service in the App Config, not a router Artifact._

_Amended by [ADR 0035](0035-app-machines.md) (2026-12-31): with App machines on, the gate also runs at each Worker's own listener, and every handler that reaches a gated Worker requests the capability. A capability grant for the Primary Worker names the App's machine as the receiving node; for any other Worker it stays the Tailnet node._

## Policy and ingress contract

The Worker accepts `access: { policies, name? }`, with inline policies or references to stack-local Policy declarations. Group references resolve only to declared Groups or `cap-group:<slug>` labels. Policies are allow-only. V1 supports `email`, `emailDomain`, `everyone`, `group`, and `serviceToken` with `cap-service:<slug>` IDs. `everyone` still requires a proven principal. Email predicates accept only ASCII email-shaped Serve logins: local parts match exactly, and domains match the complete DNS name case-insensitively. Standalone or shared Applications, remote lookups, session and identity-provider options, and other selectors are not supported.

Use Tailscale Serve's authenticated login for user predicates. For tagged callers or operator-defined membership, accept the `organism.dev/cap/access` capability with v1 claims scoped to the exact App and deployed Worker script. For example, grant `{"v":1,"app":"books","worker":"reports","service":"ci"}` to a tagged caller to match `cap-service:ci`, or `{"v":1,"app":"books","worker":"reports","group":"finance"}` to assert membership in `cap-group:finance`. A group claim alone is not machine identity. These claims are operator assertions, not Cloudflare credentials or an enumeration of tailnet groups. The capability grant applies to the receiving node, independently of the grant to connect to the Service. Use a dedicated receiving node tag for independent Organisms to avoid reusing the same App and script scope. The App requests the capability on every one of its Serve handlers when needed; the API Service does not request it. No tsidp, cookies, public login or provisioned Cloudflare resources.

Require Landlock and a loopback origin. Serve removes supplied identity headers; the public proxy blanks Serve evidence. Neither a public request nor missing or malformed identity satisfies a gate. Any process on the host that can reach a Node's port can forge `Tailscale-User-*` headers; they are not signatures. Landlock confines Nodes, not other host processes. The host is trusted: operators must fence Node ports from other local users, for example with host firewall rules, and must not allow alternate unsanitized ingress. The router strips incoming Cloudflare Access headers and sets a compatibility email header only for an authorized Serve user. It never issues a JWT.

## Considered Options

- **Wrap every member's default fetch.** This risks gating service-binding calls and misses native static responses on singleton Apps. Reuse [ADR 0012](0012-worker-services-through-a-router.md)'s router and routed asset wrapper instead. Cron, DO alarms and internal binding dispatch need no fabricated principal.
- **Authorize the incoming Host or apparent Service.** This would gate a name instead of the Worker selected, leaving aliases and the default route ambiguous. Neither a network grant nor a capability broadens the routes a caller may open.
- **Delegate auth to Pingap, organismd or an OIDC issuer.** This would make public login or a new request-path dependency part of a tailnet-only feature. Workers requiring verified Cloudflare JWTs remain incompatible.

## Consequences

A grant to one Service no longer suffices for external access to a *gated* sibling. Ungated siblings, shared state and internal bindings retain ADR 0019 semantics; use separate Apps when trust differs. Asset-only gated Workers cost a router dispatch; `assets.runWorkerFirst` is refused in Apps routed for Access. A policy-only edit produces a new committed router configuration. The Worker view, CLI and console report only the committed mode, policy count and digest, not principals or the viewer's authorization. Fail deployment rather than approximate unsupported policy options, unsafe origin configurations or incompatible daemon versions.

The WebSocket-in-Durable-Object caveat applies only to celld 0.6.3, which drops Worker-owned upgrades across the router's service binding. Stock workerd preserves Worker-owned upgrades through the generated router; `public_router_preserves_worker_owned_websocket_upgrade` in `tests/workerd_activation.rs` opens the public socket and exchanges a message with a Worker's `WebSocketPair`.

The celld Commit could serve the requested gate change before D1 migrations finished. Workerd uses the acknowledged Commit for published ingress ([ADR 0027](0027-commit-rolls-the-app-config.md)); it does not accept a legacy policy table in Commit vars or staged Artifacts as native Access metadata.
