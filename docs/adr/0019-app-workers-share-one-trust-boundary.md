---
status: accepted
---

# An App's Workers share one trust boundary

[ADR 0010](0010-services-proxy-to-one-node.md) gave each App its own Service, name, certificate and tags, so tailnet grants and approvals apply per App. [ADR 0012](0012-worker-services-through-a-router.md) (as amended by [ADR 0013](0013-worker-is-the-deploy-unit.md)) gives each Worker with `workersDev` on a Service of its own, `svc:<script>` with its own tags, all proxying to the App's one Node, where the router picks a Worker by the request's whole `Host` among its public hostnames, else by the first label of the `Host`. Per-Worker tags read as though a grant to one Worker's Service reaches only that Worker. It doesn't: ADR 0010's per-App boundary still holds, and is the only one.

_Amended by [ADR 0034](0034-app-machines.md) (2026-12-31): with App machines on, each address leads to one Worker whatever the `Host`, so per-Worker tags do restrict callers from outside the App. Inside it nothing changes: its Workers still share one trust boundary._

Tailscale Serve (read from tailscaled v1.98.9's `ipn/ipnlocal/serve.go` source, not exercised live) picks the Service by the connection's VIP address and the handler by the TLS SNI, then forwards the client's `Host` unchanged (`X-Forwarded-Host` repeats it). It never checks `Host` against the SNI, and it sends no header naming the Service or the SNI: its `Tailscale-User-*` identity headers name the caller, and only an untagged one, and `Tailscale-App-Capabilities` carries the caller's grant capabilities, not the Service. So nothing the router sees tells it which Service a request arrived on. A tailnet client granted only `svc:a` can connect to it with SNI `a.<tailnet>` and send `Host: b.<tailnet>`, and the router sends the request to Worker `b`. A `Host` that is one of the App's public hostnames reaches that hostname's Worker, and a `Host` naming no Worker reaches the App's `defaultScript`, whether or not either has a Service of its own.

We accept that as the model: every Worker of an App shares one trust boundary. A grant to any of an App's Services reaches every Worker of the App the router routes to: each with a Service or a public hostname, and its anchor (`defaultScript`). Per-Worker Service tags choose which tailnet clients can open a connection to the App and how each Service is approved and named; they don't isolate the App's Workers from each other. Workers that need separate trust go in separate Apps: a stack splits them by not joining them with service bindings (Workers joined by service bindings, in either direction, are one App; ADR 0013). ADR 0012's routing is unchanged. See [ADR 0022](0022-worker-access-policies.md) for optional tailnet ingress gates within this trust boundary.

The boundary was already the App in every other respect: an App's Workers run on one Node, keep their data in one Prefix ([ADR 0002](0002-one-app-one-fleet-one-prefix.md)) under one storage credential ([ADR 0015](0015-per-app-storage-credentials.md)), call each other through service bindings, and share the App's Brokered secrets ([ADR 0005](0005-brokered-secrets-entry-wrapper.md)).

## Considered Options

- **A distinct Serve proxy path per Service.** ADR 0012 rejected it because Serve keeps `Host`. Serve prepends the proxy URL's path, so `Proxy: "http://127.0.0.1:<port>/<label>"` would give the router a first path segment no client can forge, which it would read and strip. But every request through Pingap or an operator's ingress would need the same convention or fall back to `Host`, which brings the forgeable path back, and isolation between Workers that call each other through service bindings would still be partial. Not worth it while separate Apps give real isolation.
- **Telling Services apart by grant capability.** A per-Service `AcceptAppCaps` handler would have Serve forward the caller's capabilities for that Service, from which the router could infer the Service. It identifies grants, not the Service, and would tie routing to the tailnet's policy file, which organismd never edits.
- **Refusing a `Host` that differs from the SNI in organismd.** organismd isn't in an App's request path (ADR 0010), and Serve doesn't forward the SNI, so nothing downstream can make that check.

## Consequences

- No runtime change: the router, Serve's configuration and each Worker Service's tags stay as they are.
- A single-Worker App is unaffected: it has one Service and no router.
- The public path is not affected the same way: Pingap routes only an App's configured hostnames, and the router matches those whole before any Service label ([ADR 0011](0011-landlock-node-sandbox-and-public-endpoint.md), as amended by ADR 0013).
- `docs/networking.md` and the Tailscale rule say that per-Worker tags don't isolate Workers within an App and point at separate Apps.
- Should Serve ever forward the Service it selected, the router could check it, and this ADR would be revisited.
