# Serve Apps publicly

A Worker can opt into public hostnames. organismd runs [`cloudflared`](https://developers.cloudflare.com/cloudflare-one/connections/connect-networks/) and [Pingap](https://github.com/vicanso/pingap) itself, only while it holds the Bucket lease: the tunnel carries each request from Cloudflare's edge to Pingap on a loopback port, and Pingap routes it by `Host` straight to the App's Instance. Add a `public` section to the config:

```jsonc
"public": {
  "domains": ["apps.example.com"],                 // each App's hostname is one label under one of these
  "tunnelTokenFile": "/run/credentials/organismd/tunnel-token", // the tunnel's token, mode 0600
  "pingap": { "listen": "127.0.0.1:8090" },        // loopback, outside `portRange`; no Worker may connect to this port
}
```

Set up once, outside organismd:

1. **Binaries.** Put `pingap` 0.15 or newer and `cloudflared` 2025.4.0 or newer (the first with `--token-file`) on organismd's `PATH`. organismd refuses to start without them.
2. **Tunnel.** Create a remotely-managed Cloudflare Tunnel. In its public hostname (ingress) settings, send `*.<domain>` to `http://<pingap.listen>` for each domain, followed by a final catch-all answering `http_status:404`.
3. **DNS.** Add a proxied wildcard record, `*.<domain>` as a CNAME to `<tunnel id>.cfargotunnel.com`, for each domain.
4. **Token.** Write the tunnel's token to a file owned by organismd's user with mode 0600, and name it in `tunnelTokenFile`; organismd refuses a token file anyone else can read. Never put the token in the config or the environment. Under systemd, `LoadCredential=` can supply it, as it can the secrets identity (`organism-secrets-identity`).

In a stack, a Worker's stock `domain` prop gives it public hostnames, as it does on Cloudflare: `domain: "shop.apps.example.com"`, or `domain: { name: "shop.apps.example.com", aliases: ["www.apps.example.com"] }` for more than one. Each must be exactly one label under one of the `domains`, so the wildcard record and certificate cover it (list a deeper domain to allow deeper names); `redirects` and zone props are refused. The Worker's `url` is then `https://<domain name>`, and its `urls` and `domain` attributes list them all. The App's Commit carries each Worker's hostnames, and organismd refuses them on an Organism without a `public` section, outside the domains, or when another App holds one. Changing them rewrites the App's routes without restarting its Instance. `GET /apps/{name}` and `organismctl app show` report each Worker's hostnames and URLs, and `organismctl status` prints a `Public:` line with Pingap's and `cloudflared`'s state.

A Roll waits until Pingap proxies to the new Instance before the old one hands off, and deleting an App stops its Instance while its route stays, so the requests it accepted reach their clients, then removes the route. Pingap overwrites `X-Forwarded-For` with Cloudflare's `Cf-Connecting-Ip` and sets `X-Forwarded-Proto: https`, sets the Tailscale identity headers (`Tailscale-User-Login`, `-User-Name`, `-User-Profile-Pic`, `Tailscale-App-Capabilities`, `Tailscale-Headers-Info`, `Tailscale-Funnel-Request`) to empty values so no public client can forge one, and passes every other client header through. A Worker should treat an empty `Tailscale-User-Login` as no caller. organismd applies no rate limits; configure them at Cloudflare's edge.
