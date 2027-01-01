# Reach your Apps

Without either section below, each App answers only on a loopback port of the host, which changes with every deploy.

The website has the setup steps for [Tailscale](https://organismd.dev/docs/tailscale) and [public hostnames](https://organismd.dev/docs/public-hostnames). For exact behavior and edge cases, see the `operate-organism` skill's [Tailscale](../skills/operate-organism/references/tailscale.md) and [public hostnames](../skills/operate-organism/references/public-hostnames.md) references.

## Join a tailnet

organismd joins your tailnet as its own node and gives each Worker a private address, `https://<worker>.<tailnet>.ts.net`.

1. In the tailnet policy, let `tag:organism` own itself and `tag:organism-svc`, approve it as the host of `tag:organism-svc` services, and grant your members port 443 on them.
2. Create an OAuth client with the `auth_keys` and `services` write scopes, holding only `tag:organism`. Put its secret in `ORGANISM_TAILSCALE_CLIENT_SECRET`.
3. Add the section, with `tailscaled` 1.98.9 or newer on organismd's `PATH`, and restart:

```jsonc
"tailscale": {
  "port": 41642,                          // optional; open it in the firewall for direct connections
  "apiService": "organism-api",           // optional; serves the API over HTTPS
  "apiServiceTags": ["tag:organism-api"], // needs its own policy rules
}
```

`organismctl status` shows each service's state. `awaitingApproval` means that the policy hasn't approved the node.

Workers of one App are not isolated from each other: whoever reaches one of its services can reach them all. Put Workers that need separate trust in separate Apps. With `tailscale.appMachines` on, a service reaches only its own Worker from outside, but Workers of one App still call each other.

### What Workers can call

By default a Worker can call the internet, your LAN and the tailnet, and the tailnet sees its calls as the host's own. With `tailscale.appMachines` on, each App's outbound calls go through a small process of its own, which refuses every tailnet address and name. A refused `fetch` answers 403 with an `organism-outbound-refused` header that says why, and `organismctl status` counts refusals per App.

To let an App call something on the tailnet, declare it on any of its Workers. The App calls it as its own machine, so your policy decides too:

```ts
organism: {
  outbound: [{ worker: reports.workerName }, { machine: "db", ports: [5432] }],
},
```

Only an App with a machine of its own can declare destinations. A service must not trust identity headers on a port an App reaches with `connect()`.

An App takes the setting up at its next deploy that changes something. On macOS, sockets opened with `connect()` can't use TLS then, so a database driver that needs TLS stops working there.

That setting also gives each App a machine of its own, which serves its primary Worker at the same URL. An existing App moves to it at its next Commit, with an outage of a minute or two. Let `tag:organism` own `tag:organism-app` in the policy, and grant your members port 443 on it, before you turn it on.

## Serve Apps publicly

A Worker with a `domain` is served on the internet through a Cloudflare Tunnel, with no inbound port open.

1. Put `pingap` 0.15 or newer and `cloudflared` 2025.4.0 or newer on organismd's `PATH`.
2. Create a remotely managed tunnel that sends `*.<domain>` to `http://127.0.0.1:8090`, with `http_status:404` as the catch-all.
3. Add a proxied CNAME for `*.<domain>` to `<tunnel id>.cfargotunnel.com`.
4. Save the tunnel's token in a file owned by organismd's user, mode 0600.
5. Add the section and restart:

```jsonc
"public": {
  "domains": ["apps.example.com"],
  "tunnelTokenFile": "/etc/organism/tunnel-token",
  "pingap": { "listen": "127.0.0.1:8090" },
}
```

There is no login or rate limit in front of a public hostname. Add those at Cloudflare's edge.
