---
status: accepted
---

# Services proxy straight to an App's single Node; Ingress and Hosts are removed

Ingress kept organismd in every App request to do Host routing and round-robin across an App's Nodes. Tailscale Serve proxies each Service port to exactly one backend and does no health checking, so a Service can't replace that round-robin. We removed Ingress and Hosts, and an App now runs exactly one Node. Its Service, `svc:<app>`, proxies HTTPS 443 straight to that Node's loopback public port. organismd stays out of the request path. An Organism without Tailscale exposes the Node's loopback port for an external ingress, which the operator runs.

_Amended by [ADR 0027](0027-commit-rolls-the-app-config.md) (2026-12-14): under workerd an App has one Instance, Rolled onto a generated App Config, and the Roll's health gate is `/ready`. Node reads as Instance, Fleet as Cluster, and the celld write-latency details below are history. `rollTimeoutSeconds` stays a top-level setting (default 120)._

_Amended by [ADR 0035](0035-app-machines.md) (2026-12-31): with App machines on, each Worker's address proxies to a loopback port of its own on the Instance, not to the public port, and the Primary Worker's address is the App's machine instead of a Service._

## Considered Options

- **One active target among several Nodes.** celld forwards each call to the Node that owns the cell, so pointing a Service at one Node is correct. But extra Nodes on one host add no protection against losing that host, and organismd would have to move the target. Not worth the moving parts for a single device.
- **A per-App round-robin proxy in organismd.** Keeps celld's recommended load balancing, but it is Ingress without Host routing and keeps organismd in the request path.
- **Keeping Ingress for Organisms without Tailscale.** Keeps Host routing alive for one mode; an external ingress pointed at the Node's port covers it.
- **A stable alias Service name that a Replacement takes over.** Would bring back claim and conflict rules. The Service name stays tied to the App name instead.

## Consequences

- Every write waits for the bucket: a lone celld Node has no peer to hold a copy. In celld's own measurement that is about 600 ms per write, versus about 25 ms with a second Node. Nothing takes over the App's cells while a crashed Node restarts.
- A Replacement gets a new Service URL. The newest-claim Host cutover in ADR 0007 no longer exists.
- A configuration change Rolls the App: a new Node (`<app>.<generation>`, its own data directory and port) starts while the old one serves, briefly exceeding the memory budget. Once the new Node is healthy, organismd swaps the Serve target in place and retires the old Node with a handoff. A request arriving at the instant of the swap can get a 503. A Node that is not healthy within `rollTimeoutSeconds` is stopped and the old Node keeps serving.
- A Node's public port lasts for the life of that Node: crash restarts and Commits keep it, and a Roll changes it. An external ingress must follow the new port after each Roll.
- A Service stays advertised while its Node is unhealthy, so clients get Serve's 502. A clean stop or App deletion stops the Node while its Service stays advertised and served, so celld finishes the requests it accepted and its 503 `{"draining":true}` turns new ones away, and only then unadvertises and clears the Serve config. Unadvertising first lost those responses in live validation: it drops the established tailnet connections about 0.4 s later (see the plan's [known limits](../plans/tailscale-service-mesh.md#known-limits)). From the Node's exit until the unadvertise, clients get Serve's 502.
- An optional API Service, named in `tailscale.apiService`, exposes `api.listen` over HTTPS 443. The bearer token still applies.
- The tailscaled minimum rises to 1.98.9 for the Serve and Services fixes in TS-2026-005, TS-2026-007 and TS-2026-008.
- Each App, and the API Service, is its own Service with its own name, certificate and tags, so tailnet grants and approvals apply per App, and one App's Serve entry never routes another's requests.
- Tags decide who reaches an App, so a Service whose tags can't be changed is neither advertised nor served until the new tags apply, and its state reports why. The same holds when the answer to a redefinition is lost, since the applied tags are then unknown. A tag change that fails therefore costs availability rather than leaving the old audience with access to what was just Committed. Failing the Commit instead was not chosen: a Service's state never fails a Commit, and organismd retries the definition on its own. The old tags still apply while the redefinition is under way.
- Apps stay tailnet-only here; [ADR 0011](0011-landlock-node-sandbox-and-public-endpoint.md) adds an opt-in public hostname through Cloudflare Tunnel and Pingap, which also proxies straight to the App's Node.
- [ADR 0012](0012-worker-services-through-a-router.md) amends this one: each of an App's Worker Services is a Service of its own, proxying to the App's same Node.
- [ADR 0013](0013-worker-is-the-deploy-unit.md) amends this one: an App no longer has a Service of its own. Each Worker with `workersDev` on has its own, `svc:<script>`, set by the App's Commit; the anchor's script is the App's name, so a migrated or single-Worker App keeps `svc:<app>`. A fresh App has none until its first Commit.
