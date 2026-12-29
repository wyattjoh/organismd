# Public hostnames

A worker can be reached from the internet at a hostname you own. Organism does this with a Cloudflare Tunnel, so you open no inbound port and your home address stays out of DNS. You need a domain on Cloudflare.

Nothing is public by default. A worker gets a public hostname only if its code asks for one and the host's config allows the domain.

## How it works

```text
browser
  -> Cloudflare's edge, which terminates HTTPS
  -> Cloudflare Tunnel (cloudflared, connecting out from your host)
  -> Pingap on 127.0.0.1, which picks the app by hostname
  -> the app's workerd process
  -> the app's router, which picks the worker
```

[Pingap](https://github.com/vicanso/pingap) is a small reverse proxy. The daemon starts, configures and restarts both `pingap` and `cloudflared`, and stops them with itself. You install the binaries but do not run them.

The daemon writes one route for each hostname. A deploy that moves an app to a new port updates the route, and the old process stops only after Pingap has had time to pick up the change.

The tunnel and the DNS record are yours to create, once. Organism never calls Cloudflare's API for either, which means it needs no Cloudflare credential beyond the tunnel's own token.

## Set it up

These steps use `apps.example.com`.

1. **Create the tunnel.** In the Cloudflare dashboard, create a remotely managed tunnel. Give it a public hostname, `*.apps.example.com`, that points to `http://127.0.0.1:8090`. Set the catch-all rule to `http_status:404`.
2. **Add DNS.** Create a proxied `CNAME` for `*.apps.example.com` that points to `<tunnel id>.cfargotunnel.com`.
3. **Check the certificate.** Cloudflare's free certificate covers `example.com` and `*.example.com` only. A deeper wildcard such as `*.apps.example.com` needs an advanced certificate. To avoid that, use `example.com` itself as the domain.
4. **Save the token.** Put the tunnel's token in a file owned by the daemon's user with mode `0600`. The daemon refuses a file that anyone else can read.
5. **Install the programs.** Put `pingap` 0.15 or newer and `cloudflared` 2025.4.0 or newer on the daemon's `PATH`. On NixOS, use `extraPackages`.
6. **Configure and restart.**

```jsonc
"public": {
  "domains": ["apps.example.com"],
  "tunnelTokenFile": "/etc/organism/tunnel-token",
  "pingap": { "listen": "127.0.0.1:8090" }
}
```

`organismctl status` then prints a line for the two programs:

```text
Public: Pingap on 127.0.0.1:8090 (pingap pid 4121; cloudflared pid 4122)
```

A running process is not proof of a working tunnel. Request a hostname from outside to be sure.

## Give a worker a hostname

Use the ordinary `domain` property, as you would on Cloudflare:

```ts
yield* Cloudflare.Worker("Shop", {
  name: "shop",
  main: "./shop.ts",
  domain: {
    name: "shop.apps.example.com",
    aliases: ["www.apps.example.com"],
  },
});
```

A plain string works for a single name. The worker's `url` output becomes `https://shop.apps.example.com`.

Each hostname must be exactly one label under a listed domain. With `apps.example.com` listed, `shop.apps.example.com` is accepted; `apps.example.com` and `a.shop.apps.example.com` are refused. To allow deeper names, list the deeper domain and add its DNS record and tunnel rule.

A hostname belongs to one app at a time. A deploy that asks for a taken name fails and says which app holds it.

A worker with a `domain` still gets its [Tailscale](/docs/tailscale) service as well, if Tailscale is on. Set `workersDev: false` to have only the public name.

## What your worker sees

- `X-Forwarded-For` is the visitor's address as Cloudflare saw it. A value sent by the client is overwritten.
- `X-Forwarded-Proto` is `https`.
- The Tailscale identity headers, such as `Tailscale-User-Login`, are present but empty, so a visitor cannot forge a tailnet identity. Treat an empty value as "not signed in".
- Other headers arrive unchanged.

## Security

A public hostname has no login in front of it. Organism has no rate limiting, bot protection or firewall rules for it. Add those at Cloudflare's edge, where the traffic arrives first.

A worker with an [access policy](/docs/tailscale#limit-who-can-reach-a-worker) refuses public requests, since the policy needs a tailnet identity that these requests do not have.

Making one worker public can expose others in the same app. The app's router chooses a worker by hostname, so requests through the tunnel normally reach only the workers with public names. The rest of the app still shares a process with them. Keep private workers in a separate app if that matters to you. [Security](/docs/security) describes the boundary.

A [deploy token](/docs/api-tokens) does not limit which hostnames a stack may claim. Anyone who can deploy an app can take any free name under your listed domains.
