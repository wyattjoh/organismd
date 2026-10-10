# Tailscale Services

Read this when the target Organism has Tailscale enabled (`GET /status` reports `"tailscale": {"enabled": true, …}`) or the user wants its Apps on a tailnet. The organismd checkout's README section "Join a tailnet" is authoritative; this is the operator checklist.

## What a stack gets

On a Tailscale-enabled Organism every App gets a Tailscale Service, `svc:<app name>`, at `https://<app name>.<tailnet>.ts.net`. In the stack:

- `app.url` is that service URL, which proxies straight to the App's Node on loopback; and `app.port` is that Node's public port. Both are as of the last deploy; `GET /apps/{name}` reports the Node's current `port`. A Replacement gets a new service URL.
- The App's `tailscale` attribute holds the service's `service`, `url`, `state` and `error` as organismd reported them at the end of the deploy.
- `tailscale: { tags: ["tag:shop"] }` replaces the daemon's default service tags for that App.
- `workerServices: { greeter }` gives a Worker of the App (its Primary Worker or one it binds) its own Service, `svc:greeter` at `https://greeter.<tailnet>.ts.net`, with the App's tags, proxying to the same Node; the attribute's `tailscale.workerServices` lists each with its state. An App with more than one Worker is served by a generated router, which sends a request whose Host starts with a Worker Service's name to its Worker and the rest to the Primary Worker. Each name is unique across the Organism's Apps and Worker Services.

Pin the App's `name` to choose its service name. On an Organism without Tailscale, `url` is `http://127.0.0.1:<port>` for an external ingress to front, there is no `tailscale` attribute, and setting `tailscale.tags` is refused.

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

   Each tag an App sets for itself needs the same three rules.

2. **OAuth client** with only the `auth_keys` and `services` scopes, holding only `tag:organism`. It needs no `devices:core` scope. Its secret goes in the daemon's `ORGANISM_TAILSCALE_CLIENT_SECRET`, never the config file or a stack.

3. **Config.** The daemon config's `tailscale` section (`hostname`, `tags`, `serviceTags`) matches the policy. The optional `apiService` serves the Organism API as `svc:<apiService>` over HTTPS 443, proxying to `api.listen` (required with it); it carries the required `apiServiceTags`, never the `serviceTags`, so it needs its own `tagOwners`, `autoApprovers.services` and grant rules, and requests still need `ORGANISM_API_TOKEN`. No App may take its name.

## Reading a service's state

`organismctl status`, `organismctl app show APP_NAME`, `GET /apps/{name}` and the App's `tailscale` attribute report one of:

- `defining`: not defined yet; settles within a pass.
- `awaitingApproval`: served and advertised, but the tailnet hasn't approved the node as its host. Check `autoApprovers.services` for the service's tags.
- `serving`: reachable from devices the grants allow. The first request can take about 20 seconds while the certificate is issued.
- `conflict`: someone else's service holds the name; organismd leaves it alone. Delete it or pin another `name`.
- `error`: the latest error says why (often a tag the client can't apply); organismd retries.

None of these fails a deploy. `alchemy deploy` waits up to 30 seconds for approval, then succeeds and warns, naming the state, when the service is still `awaitingApproval`, or is `conflict` or `error`; report that warning to the user rather than treating the deploy as fully verified.

## Hazards

- **Without its service, an App is reachable only on its Node's loopback port**, or at its public hostname when it sets `public`. If Tailscale is later removed from the config, the App still runs, but only an operator's own ingress pointed at that port, and following it after each Roll, or its public route, reaches it.
- **A Roll briefly runs two Nodes.** The Service, and a public App's route, move to the new Node before the old one hands off; a request at the instant of the swap can get a 503.
- **Lost node state leaves a stale device.** Losing `<dataDir>/tailscale` makes the next start join as a new device whose hostname gains a `-N` suffix; the old, offline device stays in the tailnet until the operator removes it in the admin console, since the client has no `devices:core` scope.
