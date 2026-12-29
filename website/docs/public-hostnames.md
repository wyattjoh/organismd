# Public hostnames

A worker can be reached from the internet at a hostname you own, through a Cloudflare Tunnel. You need a domain on Cloudflare, but you open no inbound port and your address stays out of DNS.

Nothing is public by default. A worker must ask for a hostname, and the host's config must allow the domain.

Requests travel from Cloudflare through the tunnel to `cloudflared` on your host, then to [Pingap](https://github.com/vicanso/pingap), a local proxy that picks the app. The daemon runs both programs and updates the routes on each deploy.

## Set it up

You create the tunnel and the DNS record once. These steps use `apps.example.com`.

1. **Create the tunnel.** In the Cloudflare dashboard, create a remotely managed tunnel. Give it a public hostname, `*.apps.example.com`, that points to `http://127.0.0.1:8090`. Set the catch-all rule to `http_status:404`.
2. **Add DNS.** Create a proxied `CNAME` for `*.apps.example.com` that points to `<tunnel id>.cfargotunnel.com`.
3. **Check the certificate.** Cloudflare's free certificate covers only `example.com` and `*.example.com`. A deeper wildcard such as `*.apps.example.com` needs an advanced certificate. To avoid that, use `example.com` itself as the domain.
4. **Save the token.** Put the tunnel's token in a file owned by the daemon's user with mode `0600`.
5. **Install the programs.** Put `pingap` 0.15 or newer and `cloudflared` 2025.4.0 or newer on the daemon's `PATH`. On NixOS, use `extraPackages`.
6. **Configure and restart.**

```jsonc
"public": {
  "domains": ["apps.example.com"],
  "tunnelTokenFile": "/etc/organism/tunnel-token",
  "pingap": { "listen": "127.0.0.1:8090" }
}
```

`organismctl status` then shows both programs. That does not prove the tunnel works, so request a hostname from outside.

## Give a worker a hostname

Use the ordinary `domain` property. A plain string works for a single name.

```ts
yield* Cloudflare.Worker("Shop", {
  main: "./shop.ts",
  domain: {
    name: "shop.apps.example.com",
    aliases: ["www.apps.example.com"],
  },
});
```

Each hostname must be exactly one label under a listed domain, so `apps.example.com` and `a.shop.apps.example.com` are refused here. To allow deeper names, list the deeper domain and add its DNS record and tunnel rule. A deploy that asks for a name another app holds fails and names that app.

The worker keeps its [Tailscale](/docs/tailscale) service as well. Set `workersDev: false` to have only the public name.

## What your worker sees

- `X-Forwarded-For` is the visitor's address as Cloudflare saw it. A value sent by the client is overwritten.
- `X-Forwarded-Proto` is `https`.
- Tailscale identity headers, such as `Tailscale-User-Login`, are present but empty. Treat an empty value as "not signed in".

## Security

- **There is no login, rate limiting, bot protection or firewall** in front of a public hostname. Add those at Cloudflare's edge.
- **A worker with an [access policy](/docs/tailscale#limit-who-can-reach-a-worker) refuses public requests**, because they carry no tailnet identity.
- **Other workers in the same app share a process with the public one.** Requests through the tunnel normally reach only workers with public names, but keep private workers in a separate app if that matters to you. See [security](/docs/security).
- **A [deploy token](/docs/api-tokens) does not limit hostnames.** Anyone who can deploy an app can take any free name under your listed domains.
