# Replace Ingress with Tailscale Services

Status: agreed implementation plan, October 7, 2026. Decision record:
[ADR 0010](../adr/0010-services-proxy-to-one-node.md).

## Outcome

Remove the Organism's shared Ingress on a single device. Each App runs exactly
one Node, and its Service, `svc:<app>`, proxies HTTPS 443 straight to that
Node's loopback public port. organismd is never in an App's request path. An
Organism without Tailscale exposes each App's Node port so an operator can run
their own ingress in front of it. An optional API Service exposes the Organism
API over HTTPS.

Running Apps across several devices is out of scope; see [Future](#future).
Nothing has launched, so removed fields and behavior are dropped outright, with
no compatibility handling or Registry migration.

## Decisions

### Apps and Nodes

- Every App runs exactly one Node. Remove `nodes` from the Registry, the API,
  organismctl (`--nodes`), and the Alchemy `Organism.App` props.
- Remove `hosts`, Host routing, newest-claim cutover, `hostConflicts`, and
  `winner` everywhere, including the console stack's `CONSOLE_HOST`.
- A Node's public port lasts for the life of that Node. A crash restart and a
  Commit keep it; a Roll changes it. If a crash restart finds the port taken,
  allocate a new one and update the Serve target.
- Node identity is `<app>.<generation>` with a data directory per generation.
  A crash restart keeps the generation; a Roll increments it. Delete the old
  generation's data directory after its handoff completes.

### Services

- `svc:<app>` keeps the existing define → configure → advertise order,
  ownership marker, and foreign-Service conflict handling. Its Serve target
  becomes `http://127.0.0.1:<node public port>` instead of Ingress.
- A Service stays advertised while its Node is unhealthy; clients get Serve's
  502. Approval and backend health remain distinct facts in status.
- Clean stop and App deletion: unadvertise, stop the Node (celld finishes the
  requests it already accepted), then clear that Service's Serve config. App
  deletion then deletes the definition, as today. This replaces the current
  immediate clear in `drain` and `remove_service`.
- Raise the tailscaled minimum (`MIN_VERSION`, devenv pin) from 1.94 to 1.98.9.
- A Replacement gets a new Service URL. Document this for stack authors.

### API Service

- Optional `tailscale.apiService` (no default). Setting it requires `api.listen`.
- organismd defines it with port `tcp:443`, serves HTTPS 443 by proxying to
  `api.listen`, and advertises it like an App Service, with its own ownership
  marker. The bearer token still applies.
- Refuse an App whose name matches the API Service name. A definition without
  organismd's marker is a conflict, and organismd never touches it.
- Report its state in status alongside App Services.

### Rolls

A configuration change (memory, environment, placement weight, container
settings) Rolls the App:

1. Start a new Node at the next generation with its own data directory and port.
   It gets the App's full memory share; the budget is exceeded until the old
   Node exits, and status flags the Roll.
2. Wait for the new Node's celld health check to pass, bounded by the new
   `celld.rollTimeoutSeconds` (default 120).
3. On success, swap the Serve target in place while the Service stays
   advertised, then retire the old Node with a celld handoff and delete its data
   directory. A request arriving at the instant of the swap can get a 503.
4. On timeout, stop the new Node, keep the old Node serving with its previous
   configuration, and report the failed Roll in status and to Alchemy.

### Organisms without Tailscale

Nodes keep loopback, auto-assigned public ports. Status and Alchemy report the
port; the operator's external ingress follows it after each Roll.

### Alchemy outputs

- `url`: the Service's HTTPS URL when Tailscale is enabled, otherwise
  `http://127.0.0.1:<port>`.
- `port`: the Node's current public port, for external ingresses.
- Remove `urls` and every HTTP Host fallback.

### Out of scope

- The runtime secret broker stays on its loopback `secrets.listen` listener;
  embedded broker URLs are unchanged.
- Backend health checks or retries in front of the Node.

## Implementation surfaces

| Area | Files | Change |
| --- | --- | --- |
| App request path | `src/ingress.rs`, `src/daemon.rs` | Delete Ingress and its startup binding |
| Configuration | `src/config.rs` | Remove `ingress`; add `tailscale.apiService`, `celld.rollTimeoutSeconds` |
| Registry and API | `src/registry.rs`, `src/api.rs` | Remove `nodes` and `hosts`; refuse an App named like the API Service |
| Node lifecycle | `src/supervisor.rs`, `src/supervisor/change.rs`, `src/celld.rs` | One Node per App, generation identity, port lifetime, overlapping Roll |
| Tailnet | `src/tailscale.rs` | Target the Node, API Service, stop ordering, version floor |
| Status | `src/supervisor/status.rs` | Node port, Roll state, API Service state; drop Host fields |
| Consumers | `packages/alchemy/src/app.ts`, `packages/console`, organismctl | `url`/`port` outputs, drop `nodes`/`hosts` |
| Verification | `tests/`, `packages/alchemy/test/stack/`, `tests/harness/tailscale.rs` | Replace Ingress assertions with Service or Node-port requests |
| Documentation | `README.md`, `CONTEXT.md`, `.claude/rules/`, `AGENTS.md` | Remove Ingress and Host guidance |

## Implementation sequence

1. **Single Node per App.** Remove `nodes`, fix every App at one Node, and
   adopt generation identity. Ingress still routes during this step.
2. **Direct Service targets.** Point each Service at its Node, change stop
   and deletion ordering, raise the tailscaled minimum, and report the Node port.
3. **Overlapping Rolls.** Implement the Roll with health-gated swap, timeout
   rollback, and old-generation cleanup.
4. **Remove Ingress and Hosts.** Delete Ingress, `hosts`, and their config,
   status fields, tests, and benchmarks. Update Alchemy outputs and the console.
5. **API Service.** Add `tailscale.apiService` with collision checks and status.
6. **Documentation and validation.** Update the README, rules, and AGENTS.md. Run
   `devenv test`, then validate HTTPS, approval, a Roll, and WebSockets against a
   live tailnet. Fake-Tailscale tests do not prove live routing.

## Acceptance criteria

- No Ingress code, `ingress` configuration, Hosts, or `nodes` remain.
- With Tailscale, `https://<app>.<tailnet>.ts.net` reaches the App's Node with
  organismd out of the path. Without Tailscale, the reported loopback port does.
- A Roll keeps the App serving apart from the swap-instant 503 window. A Node that
  never becomes healthy leaves the old Node serving and reports the failure.
- A Commit and a crash restart keep the Node's port.
- Clean stop and deletion finish accepted requests before clearing Serve config.
- The API Service, when configured, serves the API over HTTPS 443 with bearer
  authentication and refuses a colliding App name.
- organismd refuses tailscaled older than 1.98.9.
- `devenv test` passes, and live tailnet checks pass.

## Known limits

- A single Node writes at bucket latency, and nothing takes over the App's
  cells while a crashed Node restarts.
- Serve does not health-check the Node; an unhealthy Node returns 502.
- In-flight requests get up to ~2 s to finish on a clean stop or delete: celld
  0.6.0's Preserve shutdown bounds its connection grace at
  `min(2 s, drain_no_progress_ms / 4)`, about
  `min(2 s, CELLD_SHUTDOWN_TOTAL_MS × 5/32)`, and cuts a longer request.
- Tailscale Services are limited to 10 per user unless sales raises it
  ([GA announcement](https://tailscale.com/blog/services-ga)). Each App and the
  API Service use one.
- Open Tailscale issue [#19666](https://github.com/tailscale/tailscale/issues/19666):
  a Service host that rejoins with a new node identity can stay unreachable. Keep
  the Tailnet node's state in the data directory.
- Open issue [#18827](https://github.com/tailscale/tailscale/issues/18827)
  reports Serve WebSockets dropping on some hosts; include WebSockets in live
  validation.

## Future

Running one App on several devices needs a device-supervisor role, assignment
fencing derived from the Bucket lease, scoped device credentials, globally
unique Node identities, cross-device celld peer connectivity, and a reachable
secret broker. Tailscale fails over between Service hosts by default and spreads
load only with Regional Routing (Premium and Enterprise). Revisit those designs
when multi-device placement is in scope.

## References

- [Tailscale Services](https://tailscale.com/docs/features/tailscale-services)
- [Service configuration file](https://tailscale.com/docs/reference/tailscale-services-configuration-file)
- [Serve CLI](https://tailscale.com/docs/reference/tailscale-cli/serve)
- [Services REST API](https://tailscale.com/api#tag/services)
- [Tailscale v1.98.9 changelog](https://tailscale.com/changelog) (TS-2026-005, -007, -008)
- [celld v0.6.0 docs](https://github.com/denoland/celld/blob/v0.6.0/docs/README.md)
  and [guarantees](https://github.com/denoland/celld/blob/v0.6.0/docs/guarantees.md)
