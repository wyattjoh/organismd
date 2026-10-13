---
status: accepted
---

# Serve public Apps through Cloudflare Tunnel and Pingap, and run every Node in its own Landlock domain

Apps were tailnet-only ([ADR 0010](0010-services-proxy-to-one-node.md)). An App may now opt into a public hostname (`public: { hostname? }`, by default `<app>.<first public domain>`): Cloudflare Tunnel carries the request to Pingap on a loopback port, and Pingap routes it by `Host` straight to the App's Node. organismd runs `cloudflared` and Pingap itself as lease-bound children, the way it runs `tailscaled` ([ADR 0009](0009-managed-tailscaled.md)), so the operator installs the two binaries and configures nothing else on the host. Public exposure raises the stakes of SSRF and remote code execution in Worker code, and every Node runs with organismd's uid, so a compromised Worker could otherwise read organismd's credentials and every App's data, reach other Apps' Nodes and the TCP API, and rewrite or kill the proxy. So every Node now runs in its own Landlock domain: `sandbox.mode` is `landlock` by default, and organismd refuses to start without Landlock ABI 9 (Linux 7.1) unless the operator sets `none`. A Node may read and write only its own data directory, read and execute celld and the system libraries, read the host files name resolution, TLS and celld need (plus `sandbox.readPaths`), connect to any TCP port except `celld.portRange` and the TCP API's, connect to its own App's ports, and bind only its own; it can't signal or reach abstract UNIX sockets outside its domain. To name a Node's ports ahead of time, each App owns a deterministic block of four ports in `celld.portRange`, and a Roll alternates between the block's two slots. Alongside it, the secrets identity moved from the environment to a file (`secrets.identityFile` or the systemd credential `organism-secrets-identity`) and organismd makes itself non-dumpable, so no process of its uid reads the identity from `/proc`. Only the Apps `sandbox.apiApps` names, such as the console, may connect to the TCP API. Container Apps are refused under `landlock` until a follow-up grants Nodes the engine's socket.

## Considered Options

- **Tailscale Funnel.** Funnel publishes only `*.ts.net` names, on ports 443, 8443 and 10000, so no App could have a hostname under the operator's domain, and Apps sharing the node's name would need path or port routing organismd would have to own. TLS would terminate on organismd's node, and the public and tailnet paths would share one Serve config, so a mistake in one exposes the other. Cloudflare Tunnel gives each App its own hostname under the operator's domain with TLS at the edge, and keeps the public path apart from the tailnet.
- **A uid per Node.** The kernel's own isolation, but organismd would need `CAP_SETUID`, `CAP_SETGID`, `CAP_KILL`, `CAP_CHOWN` and `CAP_FOWNER`, close to running as root; every socket-ownership check (the API socket, tailscaled's LocalAPI, a Node's descriptors) would have to accept other uids; and container Apps would need each uid in the docker group, which is root-equivalent.
- **User namespaces.** Unprivileged user namespaces are disabled or restricted on hardened hosts, and a namespaced Node still needs its network and filesystem views built and torn down per Node, which is a container runtime organismd would own.
- **A microVM per Node.** The strongest boundary, but a kernel, image and memory reservation per Node on a host that runs one Node per App, and celld would need its bucket, ports and data directory carried into the guest.
- **Operator-run ingress.** Leaves the proxy and tunnel outside the Bucket lease, so a host that lost the lease could keep serving, and every Roll's port change would have to reach a config organismd doesn't own.

## Consequences

- All Apps still share one set of bucket credentials ([ADR 0002](0002-one-app-one-fleet-one-prefix.md)), and every Node holds them. A V8 escape in one App can rewrite another App's Deployment in the bucket, which then runs as that App. This is the biggest remaining gap; [ADR 0015](0015-per-app-storage-credentials.md)'s `prefix` mode closes it by giving each Node a key that reaches only its App's Prefix.
- Landlock filters TCP ports only. UDP and connections to LAN or tailnet hosts are not filtered.
- A V8 escape stays inside its Node's sandbox but keeps everything that Node has: its own data directory, its App's Durable Object state and the bucket credentials.
- The denied ports are denied on every host, not only loopback: a Worker can't fetch any address on a port in `celld.portRange` or on the TCP API's port. Narrow the range to keep it clear of ports Workers need.
- `celld.portRange` must stay out of the kernel's ephemeral range, which organismd refuses at start under `landlock`.
- Rate limiting is left to Cloudflare's edge; Pingap's `limit` plugin is not wired.
- Pingap can't remove request headers, only overwrite them, so each route overwrites `X-Forwarded-For` with `Cf-Connecting-Ip` and sets `X-Forwarded-Proto: https`; any other header a client sends reaches the Worker.
- A Roll waits for both Serve and Pingap to leave the old Node's port before handing off, and a delete removes the public route only once the Node has stopped, as it does the Service.
- [ADR 0013](0013-worker-is-the-deploy-unit.md) amends this one: a public hostname is a Worker's, from Cloudflare's `domain` (its `name` and `aliases`), carried in the App's Commit. An App no longer has a `public` setting or a default `<app>.<first domain>` hostname.
- Hosts provide the secrets identity and the tunnel token as files. A systemd unit (strix's, outside this repository) supplies the identity with `LoadCredential=` and names the token file in `public.tunnelTokenFile`.

## Amendments

- [ADR 0015](0015-per-app-storage-credentials.md) closes the shared-credentials consequence: in `prefix` mode a Node holds only its App's key, which can't reach another Prefix or `_organism/`.
