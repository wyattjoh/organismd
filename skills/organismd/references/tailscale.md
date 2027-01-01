# Tailscale Services

Read this when the target Organism has Tailscale enabled (`GET /status` reports `"tailscale": {"enabled": true, …}`) or the user wants its Apps on a tailnet. The `operate-organism` skill's Tailscale reference is authoritative; this is the operator checklist.

## What a stack gets

On a Tailscale-enabled Organism every Worker gets a Tailscale Service of its own, `svc:<script>`, at `https://<script>.<tailnet>.ts.net`, unless its `workersDev` is `false`. In the stack:

- `worker.url` is that service URL (unless the Worker has a `domain`, whose URL comes first), which proxies straight to its App's Instance on loopback; `Organism.attributesOf(worker).port` is that Instance's public port. Both are as of the last deploy; `GET /apps/{name}` reports the Instance's current `port`.
- `Organism.attributesOf(worker).service` holds the service's `service`, `url`, `state` and `error` as organismd reported them at the end of the deploy.
- `organism: { tailscale: { tags: ["tag:shop"] } }` on a Worker replaces the daemon's default service tags for that Worker's service. Tags don't isolate Workers of one App: a client that reaches any of the App's services reaches every Worker of it, so Workers needing separate trust go in separate Apps (ADR 0019). On an Organism with `tailscale.appMachines` on, a service reaches only its own Worker from outside; the App stays the trust boundary, since its Workers still call each other.
- `organism: { outbound: [{ worker: other.workerName }, { machine: "db", ports: [5432] }] }` declares the tailnet destinations an App with a machine of its own may call; every other one is refused. App-wide, as `memoryMb` is. Call a Worker with `fetch` or a WebSocket on 443, never `connect()`. In a raw TCP call read the reply before closing. The plan is refused unless `GET /status` reports `workerdCommitOutbound: true`.
- Every App is served by the generated `__organism-router` service in its App Config, which sends a request whose Host starts with a Worker's script name to that Worker and the rest to the primary Worker, whose script is the App's name. Each script name with a service is unique across the Organism's Apps and services.

Pin a Worker's `name` to choose its service name. On an Organism without Tailscale, `url` is `http://127.0.0.1:<port>` for an external ingress to front, there is no `service` attribute, and setting `organism.tailscale.tags` or `appTags` is refused.

## Operator prerequisites

organismd automates none of these; confirm them with the user before relying on a service URL.

1. **Policy file.** `tag:organism` (the node's tag) owns itself and every service tag, approval and access key on the service tag, so they cover every current and future App:

   ```jsonc
   "tagOwners": {
     "tag:organism": ["tag:organism"],
     "tag:organism-svc": ["tag:organism"]
   },
   "autoApprovers": { "services": { "tag:organism-svc": ["tag:organism"] } },
   "grants": [{ "src": ["autogroup:member"], "dst": ["tag:organism-svc"], "ip": ["443"] }]
   ```

   Each tag a Worker sets for itself needs the same three rules.

2. **OAuth client** with only the `auth_keys` and `services` scopes, holding only `tag:organism`. It needs no `devices:core` scope. Its secret goes in the daemon's `ORGANISM_TAILSCALE_CLIENT_SECRET`, never the config file or a stack.

3. **App machines**, only when the operator turns `tailscale.appMachines` on: `tag:organism` also owns `tag:organism-app`, with a grant to it on 443. Each App then has, from its next Commit on, a machine that serves its primary Worker at the URL its service would have; its tags are the App-wide `organism.tailscale.appTags`, which any Worker of the App may set, else that Worker's `organism.tailscale.tags` (refused when the two differ), else the operator's default; each tag needs the same owner and grant, and a change makes the machine log out and join again: same name, another device id and address, and the App off the tailnet for a few seconds. `appTags` on an App without a machine is refused (400). An App with services moves its primary Worker to the machine at that Commit, and a Commit that changes which Worker is primary, its script or its `workersDev` renames the machine: each takes that Worker off the tailnet until the machine has joined with a new certificate, about 35 seconds on a test tailnet. Warn the user before either.
4. **Config.** The daemon config's `tailscale` section (`hostname`, `tags`, `serviceTags`) matches the policy. The optional `apiService` serves the Organism API as `svc:<apiService>` over HTTPS 443, proxying to `api.listen` (required with it); it carries the required `apiServiceTags`, never the `serviceTags`, so it needs its own `tagOwners`, `autoApprovers.services` and grant rules, and requests still need `ORGANISM_API_TOKEN`. No App may take its name. Set `port` to a fixed UDP port and open it in the host's firewall; with the default random port, a firewall that drops unsolicited UDP keeps every client on a DERP relay, slow and high-latency.

## Reading a service's state

`organismctl status`, `organismctl app show APP_NAME`, `GET /apps/{name}` (each Worker's `service`) and the Worker's `service` attribute report one of:

- `defining`: not defined yet; settles within a pass.
- `awaitingApproval`: served and advertised, but the tailnet hasn't approved the node as its host. Check `autoApprovers.services` for the service's tags.
- `serving`: reachable from devices the grants allow. The first request can take about 20 seconds while the certificate is issued.
- `conflict`: someone else's service holds the name; organismd leaves it alone. Delete it or pin another `name`.
- `error`: the latest error says why (often a tag the client can't apply); organismd retries. When a change of tags fails, the service is neither served nor advertised until the new tags apply.

None of these fails a deploy. `alchemy deploy` waits up to 30 seconds for approval, then succeeds and warns, naming the state, when the service is still `awaitingApproval`, or is `conflict` or `error`; report that warning to the user rather than treating the deploy as fully verified.

## Hazards

- **Without its service, a Worker is reachable only on its App's Instance's loopback port**, or at its public hostname when it sets `domain`. If Tailscale is later removed from the config, the App still runs, but only an operator's own ingress pointed at that port, and following it after each Roll, or its public route, reaches it.
- **A Roll briefly runs two Instances.** The Services, and a public Worker's route, move to the new Instance before the old one hands off; a request at the instant of the swap can get a 503.
- **Lost node state leaves a stale device.** Losing `<dataDir>/tailscale` makes the next start join as a new device whose hostname gains a `-N` suffix; the old, offline device stays in the tailnet until the operator removes it in the admin console, since the client has no `devices:core` scope.
