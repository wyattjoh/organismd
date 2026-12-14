# Replace Ingress with Tailscale Services

Note: this plan predates the migration from celld to stock workerd in cluster mode ([ADR 0023](../adr/0023-stock-workerd-in-cluster-mode.md)). It is kept as history: Node now reads Instance, Fleet reads Cluster, and celld mentions describe the runtime at the time. Read `CONTEXT.md` and `.claude/rules/tailscale.md` for current behavior.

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
- Clean stop and App deletion: stop the Node while the Service stays
  advertised and served (celld finishes the requests it already accepted and
  answers new ones with a 503), then unadvertise and clear that Service's
  Serve config. App deletion then deletes the definition, as today. This
  replaces the current immediate clear in `drain` and `remove_service`.
  (Originally "unadvertise, then stop the Node"; changed in
  [#3](https://git.trex-neon.ts.net/wyattjoh/organismd/issues/3) after live
  validation lost the in-flight responses.)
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
  **Unmet at the client in the first live validation:** with the Service
  unadvertised first, celld finished them but the responses were lost.
  [#3](https://git.trex-neon.ts.net/wyattjoh/organismd/issues/3) keeps the
  Service advertised until the Node has stopped; the fake-tailnet tests pass,
  and live re-validation is pending (see [Known limits](#known-limits)).
- The API Service, when configured, serves the API over HTTPS 443 with bearer
  authentication and refuses a colliding App name.
- organismd refuses tailscaled older than 1.98.9.
- `devenv test` passes, and live tailnet checks pass. **Partly met:** every
  live check passed except clean stop, waived above (see
  [Live validation](#live-validation)).

## Known limits

- A single Node writes at bucket latency, and nothing takes over the App's
  cells while a crashed Node restarts.
- Serve does not health-check the Node; an unhealthy Node returns 502.
- About 0.4 s after a Service is unadvertised, the host's netmap update
  drops the Service's established connections, so a response still in
  flight then is lost and its client hangs until its own timeout (see
  [Live validation](#live-validation)). A clean stop or delete therefore
  unadvertises only once the Node has stopped
  ([#3](https://git.trex-neon.ts.net/wyattjoh/organismd/issues/3)): celld
  finishes the requests in flight (its connection grace is
  `min(2 s, drain_no_progress_ms / 4)`, about
  `min(2 s, CELLD_SHUTDOWN_TOTAL_MS × 5/32)`) and answers new ones with
  `503 {"draining":true}`. From the Node's exit until the unadvertise, Serve
  answers 502 (on a delete, through the Prefix and secrets cleanup that
  comes first), and after it, new requests hang until MagicDNS drops the
  name.
  Live re-validation of this order is pending.
- An open WebSocket holds a stop or delete for celld's 25 s drain deadline
  (the delete took 28.1 s in all), and its client gets no close frame: the
  connection drops when celld exits.
- The API listener closes before a clean stop drains the Nodes, so the API
  Service answers 502 during the drain.
- Each App and the API Service is a Service of its own, so its name,
  certificate, tags and grants are its own, and Serve routes each by its own
  name to one backend.
- Open Tailscale issue [#19666](https://github.com/tailscale/tailscale/issues/19666):
  a Service host that rejoins with a new node identity can stay unreachable. Keep
  the Tailnet node's state in the data directory.
- Open issue [#18827](https://github.com/tailscale/tailscale/issues/18827)
  reports Serve WebSockets dropping on some hosts; it did not reproduce in live
  validation.
- A new Service's first HTTPS requests hang for about 35–45 s after the deploy
  returns while its certificate is issued.

### Live validation

Run October 8, 2026 (UTC) on strix (`trex-neon.ts.net`, tailscaled 1.102.4,
userspace networking) at integration commit 84dafa4, with throwaway Apps
`live09` and `live09ws` deployed through `packages/alchemy` from a Mac on the
tailnet. Services were auto-approved.

| Check | Result |
| --- | --- |
| HTTPS after approval, organismd out of path | Pass. `live09` deployed 04:28:04; requests from 04:28:15 hung (10 s client timeout) until the certificate was issued, then 15/15 returned 200 from 04:28:42. `live09ws` likewise served from about 04:30:25 after a 04:29:46 deploy. Serve config: `svc:live09` `tcp:443` → `http://127.0.0.1:21970`, celld's own listener. |
| Roll keeps the App reachable | Pass. Four env-change Rolls (started 04:31:14–04:32:12, each about 1.5 s; ports 21970 → 23498 → 22303 → 24240 → 21689) inside a 120 s load run (04:31:00–04:33:00) at one request per 100 ms: 1190/1190 returned 200, no 503 at the swap. A fifth Roll (04:33:27) during 1.5 s requests: 200/200 returned 200. |
| WebSocket through Serve ≥ 10 min | Pass. Two sockets to `live09ws`, 04:30:52–04:41:55 (664 s): one echoed a message every 30 s (22/22), the other stayed idle and echoed after 11 min. Both closed normally (1000). |
| Clean stop finishes in-flight requests | **Fail at the client.** Deleting `live09` at 04:37:26.28 under 1.5 s requests every 100 ms: the Node logged completing all 11 in-flight requests (04:37:26.70–27.71) inside its drain, yet each one timed out at the client after 20 s; the four requests that followed got celld's `503 {"draining":true}`, then every request hung until MagicDNS dropped the name at 04:37:40.8. An earlier delete with a WebSocket open (04:34:31) gave the same 11 lost requests; celld's drain waited 25 s on the WebSocket (`websockets=1`) and the delete took 28.1 s, and the WebSocket client never saw a close. |
| API Service with bearer auth | Pass. `GET https://organism-api.trex-neon.ts.net/status`: 401 without a token, 401 with a wrong one, 200 with the right one. |
| Restart keeps node identity and Services | Pass, with the clean-stop loss above. `systemctl restart organism.service` at 04:42:35: node ID `nuXhFDMTTj11CNTRL` and its node key unchanged, no second device, `svc:live09ws` still targets port 23662. Over 180 s at one request per 100 ms, `live09ws` returned 1748 × 200, 5 × 503 (draining), and 30 timeouts (04:42:35.2–39.7, the 10 in flight at the stop among them); the API Service, polled every 500 ms, returned 353 × 200, one 502 and 6 timeouts (04:42:36.4–39.4). |

Follow-up bug: a deleted App's Node logs `organism: restarting in 1s` after it
exits, though no Node restarts (checked with `ps`). The supervisor should not
schedule or log a restart for a Node it is deleting.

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
