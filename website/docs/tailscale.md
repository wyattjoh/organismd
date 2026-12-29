# Tailscale

With a `tailscale` section in its config, Organism joins your tailnet as one node and gives each worker its own HTTPS address:

```text
https://<worker>.your-tailnet.ts.net
```

You do not need Tailscale installed on the host. The daemon runs its own `tailscaled`, and if the host already runs one, the two do not touch each other.

Without Tailscale, an app is reachable only at `127.0.0.1:<port>` on the host, for a proxy of your own to front.

## How it works

Each worker becomes a [Tailscale Service](https://tailscale.com/docs/features/tailscale-services): a name and address in your tailnet that is separate from the machine hosting it. A request takes this path:

```text
your laptop
  -> tailnet (WireGuard)
  -> the daemon's tailscaled, which terminates HTTPS
  -> 127.0.0.1:<port>, the app's workerd process
  -> the app's router, which picks the worker by hostname
```

The daemon is not in the request path. It defines each service through the Tailscale API, points `tailscaled` at the app's port, and then advertises it. It checks all of this every 30 seconds and after every change. When a deploy moves an app to a new port, the daemon switches the target and keeps the name, address and certificate.

`tailscaled` runs in userspace mode, so it needs no root and creates no network interface. It runs only while the daemon holds the bucket, so two hosts never serve the same Organism.

## Set it up

### 1. Edit your tailnet policy

Organism uses two tags: one for the node, one for the services it hosts. The node's tag must own both.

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

These rules cover every app you deploy later. MagicDNS and HTTPS certificates must be enabled for the tailnet.

### 2. Create an OAuth client

In the Tailscale admin console, create an OAuth client with the `auth_keys` and `services` write scopes, holding only `tag:organism`. Put its secret in the daemon's environment:

```sh
ORGANISM_TAILSCALE_CLIENT_SECRET=tskey-client-...
```

The daemon uses the secret to create a single-use key when the node joins, and to manage services. It never passes the secret to `tailscaled` or to an app.

### 3. Add the config and restart

```jsonc
"tailscale": {
  "hostname": "organism",
  "port": 41642
}
```

`tailscaled` 1.98.9 or newer must be on the daemon's `PATH`. On NixOS, set `extraPackages = [ pkgs.tailscale ]`.

Setting `port` is optional but worth doing. With a random port, a host firewall that drops unexpected UDP leaves clients on a Tailscale relay, which is slower. Choose a fixed port and open it for UDP. On NixOS, `openTailscaleFirewall = true` does that.

### 4. Check it

`organismctl status` prints the node and, once you have deployed something, each service:

```text
APP   SERVICE   STATE    URL
shop  svc:shop  serving  https://shop.your-tailnet.ts.net

Tailscale: Running as organism.your-tailnet.ts.net (tag:organism) on your-tailnet.ts.net
```

The first requests to a new service can hang for most of a minute while Tailscale issues its certificate.

## Service states

| State | Meaning | What to do |
| --- | --- | --- |
| `defining` | Not defined in the tailnet yet. | Wait a few seconds. |
| `awaitingApproval` | Advertised, but the tailnet has not approved the node as host. | Check `autoApprovers`, or approve it in the admin console. |
| `serving` | Approved and reachable by whoever your grants allow. | Nothing. |
| `conflict` | Something else already uses this name. Organism leaves it alone. | Delete that service or rename the worker. |
| `error` | The last attempt failed and will be retried. | Read the error. Often a tag the OAuth client cannot apply. |

A service problem never fails a deploy. The deploy waits up to 30 seconds for a new service to settle, then finishes with a warning.

`serving` describes the tailnet, not the app. If the app's process is down, the service stays up and answers `502`.

## Per-worker settings

Every worker gets a service unless you opt out. Two settings on the worker change that:

```ts
yield* Cloudflare.Worker("Shop", {
  name: "shop",
  main: "./shop.ts",
  organism: { tailscale: { tags: ["tag:shop"] } },
});

yield* Cloudflare.Worker("Internal", {
  main: "./internal.ts",
  workersDev: false, // no service of its own
});
```

Each extra tag needs the same three policy rules as `tag:organism-svc`.

> Tags do not isolate workers within one app. Workers joined by service bindings share a process, and the router chooses between them by the `Host` header, which the client controls. Someone who can reach any service of an app can reach all of its workers. Put workers that need separate trust in separate apps.

To check who is calling, see [access policies](#limit-who-can-reach-a-worker).

## Publishing the API

To deploy from another machine without exposing a port, publish the Organism API as a service too:

```jsonc
"api": { "listen": "127.0.0.1:8081" },
"tailscale": {
  "apiService": "organism-api",
  "apiServiceTags": ["tag:organism-api"]
}
```

Deploy to `https://organism-api.your-tailnet.ts.net`. The API has its own tags so that a grant to your apps is never also a grant to the API. Add those tags to `tagOwners` and `autoApprovers`, with a grant that names only the people and machines that deploy. Every request still needs a [token](/docs/api-tokens).

## Limit who can reach a worker

An access policy decides which people and machines on your tailnet can visit a worker. It is separate from [API tokens](/docs/api-tokens): a policy never grants access to the Organism API, and a token never gets a visitor past a policy.

By default, anyone your Tailscale grants allow to reach an app can visit its routed workers. A policy narrows that for one worker. It uses the `access` property from Alchemy's Cloudflare worker:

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

Within a policy, a visitor must match at least one `include` rule, every `require` rule and no `exclude` rule. Any one matching policy is enough, so an exclusion in one policy does not override another. Everyone else gets an empty 403 response.

| Rule | Matches |
| --- | --- |
| `everyone` | Any visitor with a proven tailnet identity |
| `email`, `emailDomain` | The visitor's Tailscale login |
| `group` | A group declared in the stack, or a `cap-group:<name>` claim |
| `serviceToken` | A `cap-service:<name>` claim, for tagged machines |

You can share rules with `Cloudflare.Access.Policy` and `Cloudflare.Access.Group` resources in the same stack. Unsupported rules fail the deploy.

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

The matching rule is `{ serviceToken: { tokenId: "cap-service:ci" } }`. The device also needs an ordinary grant to reach the app's service. Use `"group": "finance"` in place of `service` to match `cap-group:finance` for a user. A group claim alone does not identify a machine.

### How the check works

Tailscale Serve authenticates the visitor and adds identity headers. Organism's router, which runs in front of the app's workers, first selects the worker and then checks that worker's policy. It removes any `Cf-Access-Authenticated-User-Email` and `Cf-Access-Jwt-Assertion` headers the visitor sent. For an allowed user, it sets the email header itself.

### What policies do not do

- This is not Cloudflare Access. There is no login page and no signed JWT, so a worker that verifies one will not work.
- Policies work only for tailnet visitors. A gated worker returns 403 to every request from its [public hostname](/docs/public-hostnames).
- Service bindings are not checked. Another worker in the same app can call a gated worker and expose it.
- A deploy with a policy is refused unless the [sandbox](/docs/security) is on.
- The identity headers are not signed. Any process on the host that can reach the app's port can forge them.

## Limits

- The node's identity is stored in `dataDir`, not in the bucket. On a new host, or after losing that directory, Organism joins as a new device with a suffix such as `organism-1`. Services keep their names and addresses. Remove the old device yourself, since the OAuth client cannot.
- `hostname` and `tags` apply when the node joins. Changing them later has no effect on an existing node.
- If a deploy drops a service and the daemon restarts before cleaning up, the definition stays in your tailnet. Delete it in the admin console. The same goes for the API's service after you remove `apiService`.
- Everything here is private to your tailnet. For the internet, use [public hostnames](/docs/public-hostnames).
