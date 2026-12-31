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
> The setting also stops an app's workers from calling the tailnet. A refused `fetch` answers 403, and `connect()` works only without TLS.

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
- The identity headers are not signed. Any process on the host that can reach the app's port can forge them. A tailnet device cannot: the Organism node answers every TCP port of its own addresses with a 404, whatever your policy grants. UDP is still passed on to the host's loopback, so grant TCP 443 only.
<!-- /agents -->

## Limits

- On a new host, or after losing `dataDir`, Organism joins as a new device with a suffix such as `organism-1`. Services keep their addresses. Remove the old device yourself.
<!-- agents -->
- Changing `hostname` or `tags` has no effect on a node that has already joined.
- `tailscaled`'s socket is in a private directory, `$XDG_RUNTIME_DIR/organism-<hash>/`, else `$XDG_STATE_HOME/organism/run/organism-<hash>/`. The daemon creates it with mode `0700`. It refuses to start if the directory has another mode or owner or is a symlink, or if another user could replace it. The error names the directory.
<!-- /agents -->
<!-- agents -->
- A service can stay defined in your tailnet if the daemon restarts just after a deploy drops it, or after you remove `apiService`. Delete it in the admin console.
<!-- /agents -->
