# Tailscale

With a `tailscale` section in its config, Organism joins your tailnet and gives each worker a private HTTPS address, `https://<worker>.your-tailnet.ts.net`. The daemon runs its own `tailscaled`, separate from any the host already runs.

Each worker becomes a [Tailscale Service](https://tailscale.com/docs/features/tailscale-services), so its address stays the same when a deploy moves the app to another port.

## Set it up

### 1. Edit your tailnet policy

Enable MagicDNS and HTTPS certificates, then add two tags: one for the node and one for its services.

```jsonc
"tagOwners": {
  "tag:organism": ["tag:organism"],
  "tag:organism-svc": ["tag:organism"],
},
// Let the node host any service with this tag, without a click for each.
"autoApprovers": {
  "services": { "tag:organism-svc": ["tag:organism"] },
},
// Let members open those services over HTTPS.
"grants": [
  { "src": ["autogroup:member"], "dst": ["tag:organism-svc"], "ip": ["443"] },
]
```

### 2. Create an OAuth client

In the Tailscale admin console, create an OAuth client with the `auth_keys` and `services` write scopes, holding only `tag:organism`. Put its secret in the daemon's environment:

```sh
ORGANISM_TAILSCALE_CLIENT_SECRET=tskey-client-...
```

### 3. Add the config and restart

```jsonc
"tailscale": {
  "hostname": "organism",
  "port": 41642
}
```

Put `tailscaled` 1.98.9 or newer on the daemon's `PATH`. On NixOS, set `extraPackages = [ pkgs.tailscale ]`.

`port` is optional. If a host firewall forces clients onto a slower Tailscale relay, set it and open it for UDP (`openTailscaleFirewall = true` on NixOS).

### 4. Check it

After your first deploy, `organismctl status` lists each service:

```text
APP   SERVICE   STATE    URL
shop  svc:shop  serving  https://shop.your-tailnet.ts.net
```

The first requests to a new service can hang for most of a minute while Tailscale issues its certificate.

## Service states

| State | Meaning | What to do |
| --- | --- | --- |
<!-- agents -->
| `defining` | Not defined in the tailnet yet. | Wait a few seconds. |
<!-- /agents -->
| `awaitingApproval` | The tailnet has not approved the node as host. | Check `autoApprovers`, or approve it in the admin console. |
| `serving` | Reachable by whoever your grants allow. | Nothing. If the app is down, the address answers `502`. |
| `conflict` | Something else already uses this name. | Delete that service or rename the worker. |
| `error` | The last attempt failed and will be retried. | Read the error. Often the OAuth client cannot apply a tag. |

A service problem never fails a deploy. The deploy waits up to 30 seconds, then finishes with a warning.

## Per-worker settings

Give a worker's service its own tags, or turn the service off:

```ts
yield* Cloudflare.Worker("Shop", {
  main: "./shop.ts",
  organism: { tailscale: { tags: ["tag:shop"] } },
});

yield* Cloudflare.Worker("Internal", {
  main: "./internal.ts",
  workersDev: false, // no service of its own
});
```

Each extra tag needs the same three policy rules as `tag:organism-svc`.

> Tags do not isolate workers within one app. Someone who can reach any service of an app can reach all of its workers by changing the `Host` header. Put workers that need separate trust in separate apps.
>
> With [`tailscale.appMachines`](/docs/configuration#tailscale) on, each service reaches only its own worker from outside, whatever `Host` a caller sends. Workers of one app can still call each other.
>
> The setting also stops an app's workers from calling the tailnet. A refused `fetch` answers 403, and a refused `connect()` fails. On macOS, `connect()` works only without TLS.

## Publishing the API

To deploy from another machine, publish the Organism API as a service too:

```jsonc
"api": { "listen": "127.0.0.1:8081" },
"tailscale": {
  "apiService": "organism-api",
  "apiServiceTags": ["tag:organism-api"]
}
```

Add the tag to `tagOwners` and `autoApprovers`, with a grant that names only the people and machines that deploy. Then deploy to `https://organism-api.your-tailnet.ts.net` with a [token](/docs/api-tokens).

## Limit who can reach a worker

By default, anyone your Tailscale grants allow to reach an app can visit its routed workers. An access policy narrows that for one worker, through the `access` property. It does not control the Organism API, which uses [API tokens](/docs/api-tokens).

```ts
const admin = yield* Cloudflare.Worker("Admin", {
  main: "./admin.ts",
  access: {
    policies: [
      {
        decision: "allow",
        include: [{ emailDomain: { domain: "example.com" } }],
        exclude: [{ email: { email: "contractor@example.com" } }],
      },
    ],
  },
});
```

A visitor must match at least one `include` rule, every `require` rule and no `exclude` rule. Any one matching policy is enough, so an exclusion in one policy does not override another. Everyone else gets an empty 403 response.

| Rule | Matches |
| --- | --- |
| `everyone` | Any visitor with a proven tailnet identity |
| `email`, `emailDomain` | The visitor's Tailscale login |
| `group` | A group declared in the stack, or a `cap-group:<name>` claim |
| `serviceToken` | A `cap-service:<name>` claim, for tagged machines |

<!-- agents -->
You can share rules with `Cloudflare.Access.Policy` and `Cloudflare.Access.Group` resources in the same stack. Unsupported rules fail the deploy.
<!-- /agents -->

For an allowed user, your worker receives the login in the `Cf-Access-Authenticated-User-Email` header. A value sent by the visitor is removed.

<!-- agents -->
### Machines and groups

Tagged devices have no user login. To admit one, grant it a capability in your Tailscale policy. The destination is the Organism node's tag, and the app and worker names must match exactly:

```jsonc
{
  "src": ["tag:ci"],
  "dst": ["tag:organism"],
  "app": {
    "organism.dev/cap/access": [
      { "v": 1, "app": "reports", "worker": "reports", "service": "ci" }
    ]
  }
}
```

The matching rule is `{ serviceToken: { tokenId: "cap-service:ci" } }`. The device also needs an ordinary grant to reach the app's service. For users, write `"group": "finance"` in place of `service` to match `cap-group:finance`. A group claim alone does not identify a machine.
<!-- /agents -->

### What policies do not do

- This is not Cloudflare Access. There is no login page and no signed JWT, so a worker that verifies one will not work.
- A worker with a policy returns 403 to every request from its [public hostname](/docs/public-hostnames).
- Service bindings are not checked. Another worker in the same app can call a gated worker and expose it.
- A deploy with a policy is refused unless the [sandbox](/docs/security) is on.
<!-- agents -->
- The identity headers are not signed. Any process on the host that can reach the app's port can forge them. A tailnet device cannot: the Organism node and each app's machine answer every other TCP port of their own addresses with a 404, whatever your policy grants. UDP is still passed on to the host's loopback, so grant TCP 443 only.
<!-- /agents -->

## App machines

With [`tailscale.appMachines`](/docs/configuration#tailscale) on, each app joins your tailnet as its own machine, from its next deploy on. The machine serves the app's primary worker at the same address as before, `https://<worker>.<tailnet>.ts.net`. The app's other workers keep their services.

Before you turn it on, add the machines' tag to your policy:

```jsonc
"tagOwners": {
  "tag:organism-app": ["tag:organism"]
},
"grants": [
  { "src": ["autogroup:member"], "dst": ["tag:organism-app"], "ip": ["tcp:443"] }
]
```

A machine needs no approval. `organismctl status` lists each one with its state. If another device already has the name, the app's machine serves nothing and its state is `error`: free the name, then remove the app's machine from your tailnet, and it joins again.

To give an app's machine its own tags, set `appTags` on any of its workers:

```ts
organism: { tailscale: { appTags: ["tag:shop"] } },
```

Add each tag to your policy first, like `tag:organism-app`. When you change the tags, the machine leaves your tailnet and joins again. It keeps its name but gets a new address, and the app is off the tailnet for a few seconds.

An app you deployed before keeps its services until its next deploy that changes something. Then its primary worker moves from its service to the machine and keeps its URL. Expect an outage of a minute or two: the service goes first, then the machine joins and waits for a new certificate. Turn the setting on, then deploy one app at a time. An app with a machine keeps it when you turn the setting off; only deleting the app ends it.

A deploy that makes another worker primary renames the machine and swaps the two addresses, with an outage like the first.
<!-- agents -->

- The machine is named after the primary worker's script. An app whose primary worker has `workersDev` off gets a machine named after the app, which serves nothing.
- A deploy does not fail when the machine cannot join. It waits up to 30 seconds, then prints a notice.
- Renaming the primary worker's script, or turning its `workersDev` on or off, renames the machine too.
- A deploy that is refused, or whose new version doesn't start, changes nothing on your tailnet. One that fails after the daemon has recorded the new version has made the move; its error says `committed Version`, or that a D1 migration failed on the app's first deploy. The move can't be undone: a step that fails shows as the machine's `error` and is retried, after a restart too, and the primary worker is off your tailnet until it works.
- A machine gets a service's name only once that service is gone, and a service a machine's name only once that machine is logged out. A service waiting for a name is `defining` and says so.
- Without `appTags`, the machine takes its primary worker's `organism.tailscale.tags`, then the daemon's `tailscale.appTags`. Other workers' `tags` stay on their own services.
- Workers that set different `appTags`, or `appTags` that differ from the primary worker's `tags`, are refused in the plan. Order does not matter.
- A deploy that gives the machine a tag from the daemon's `tailscale.tags` or `tailscale.apiServiceTags`, in `appTags` or the primary worker's `tags`, is refused with 400. The daemon's own `tailscale.appTags` can't hold one either.
- `appTags` on an Organism without Tailscale is refused in the plan. On an app without a machine the deploy is refused with 400.
- A tag change makes a new device: same name, new device id and address. If your policy does not allow the new tags, the machine keeps its old device and serves nothing, but the app can still call out. Its state is `error` and it retries. `organismctl app show` has the reason.
- A capability grant for a primary worker's [access policy](#what-policies-do-not-do) has one of the machine's tags, by default `tag:organism-app`, as its `dst`.
- On a test tailnet callers saw 91 s of outage for the move and 61 s for a change of primary worker, nearly all of it waiting for the certificate.
- The Organism node and every app's machine share one Let's Encrypt account for each data directory, since Let's Encrypt allows 10 new accounts per IP address every 3 hours. It also allows 50 certificates every 7 days for a tailnet's name and 5 for one machine's name. A move, a rename and a restore on another host each take a new certificate, so spread a large number of apps over days.
- Deleting an app logs its machine out, which removes it from your tailnet and frees its name. If that fails, the app stays `deleting` and the daemon retries.
<!-- /agents -->

### Print the policy

After your apps are deployed, `organismctl tailnet policy` prints the tag owners, grants, service approvals and policy tests they need. Review it, fill in the commented lines marked `FILL-IN`, and merge it into your tailnet policy. Nothing is sent to Tailscale.

### Call your tailnet

An app with a machine can call only the tailnet destinations its stack declares. Name another worker, or a machine and its TCP ports:

```ts
yield* Cloudflare.Worker("Shop", {
  main: "./shop.ts",
  organism: {
    outbound: [{ worker: reports.workerName }, { machine: "db", ports: [5432] }],
  },
});
```

The app calls them as its own machine, so your policy must also grant `tag:organism-app` the access. A destination you remove stops answering at the next deploy.
<!-- agents -->

- `outbound` holds for every worker of the app. Set it on one worker, or the same on several.
- A worker is called on port 443 with `fetch` or a WebSocket. `connect()` to it is refused.
- A machine can be called over HTTP, HTTPS, WebSocket and raw TCP, on the declared ports. Do not trust identity headers there: a raw connection can carry any.
- Read the reply before you close your side of a raw TCP connection. Closing either side closes both.
- A deploy is refused when the sandbox or `tailscale.appMachines` is off.
<!-- /agents -->

## Limits

- On a new host, or after losing `dataDir`, Organism joins as a new device with a suffix such as `organism-1`. Services keep their addresses. Remove the old device yourself. An app's machine comes back as the same device if you have a [secrets identity](/docs/secrets#the-secrets-identity): Organism keeps an encrypted copy of it in your bucket. `organismctl app show` says whether there is one.
<!-- agents -->
- Changing `hostname` or `tags` has no effect on a node that has already joined.
- `tailscaled`'s socket is in a private directory, `$XDG_RUNTIME_DIR/organism-<hash>/`, else `$XDG_STATE_HOME/organism/run/organism-<hash>/`. The daemon creates it with mode `0700`. It refuses to start if the directory has another mode or owner or is a symlink, or if another user could replace it. The error names the directory.
<!-- /agents -->
<!-- agents -->
- A service can stay defined in your tailnet if the daemon restarts just after a deploy drops it, or after you remove `apiService`. Delete it in the admin console.
<!-- /agents -->
