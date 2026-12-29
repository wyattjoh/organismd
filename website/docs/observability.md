# Observability

Organism can tell you whether each app is running, which version it serves and how much memory it uses. **It cannot show you your workers' logs yet.** Read the next section before you rely on `console.log`.

## Logs

**Worker output is discarded.** Organism does not record what workerd prints. `console.log` lines and uncaught exceptions do not appear in the daemon's log, in the system journal, in the API or in the console.

The API has a log endpoint, `GET /apps/{name}/logs`, and the console has a log panel. Both are in place for when capture is added. Today the stream opens and stays empty.

Until then, send what you need somewhere yourself:

- Post errors and events from the worker to a logging service over `fetch`. Use `ctx.waitUntil` so that it does not delay the response.
- Write events to a [D1](/docs/d1) table or a [queue](/docs/queues-and-cron), and read them with `organismctl`.
- While developing, run the worker locally, where its output goes to your terminal.

There are no built-in traces, request metrics or per-request logs either.

### The daemon's own log

The daemon does log its own work to standard output and standard error. Under systemd, read it with:

```sh
journalctl -u organism -f
```

It records startup checks, app restores and restarts, out-of-memory kills, Tailscale service changes, and the output of `tailscaled`, `pingap` and `cloudflared`. If you use public hostnames, that includes Pingap's access log, which is the nearest thing to a request log. It covers public traffic only.

If a new version fails to start, the deploy's error includes what workerd printed, such as a syntax error. For an app with secrets, Organism leaves that text out in case it repeats one.

## Status

```sh
organismctl status
```

```text
APP   VERSION       CONVERGED
shop  3f9c1b7a2e40  yes

INSTANCE  PID   PUBLIC  STATE  UPTIME  RESTARTS  MEMORY  CEILING  CPU   OOM
shop/4    8123  20002   ready  2h14m   0         143MiB  1024 MB  1.2%  0

Sandbox: landlock (ABI 9)

Storage credentials: prefix (aws)
```

An instance is one running copy of an app. There is one per app, and briefly two during a deploy. The number after the slash goes up with each new version.

| Column | Meaning |
| --- | --- |
| `CONVERGED` | The app has been deployed, its process is ready and it serves the latest version. |
| `STATE` | See below. |
| `RESTARTS` | Restarts since this version started, after exits Organism did not ask for. |
| `MEMORY`, `CEILING` | Memory in use, and the limit at which the kernel kills the app. |
| `CPU` | Percent of one core over the last 5 seconds. |
| `OOM` | Out-of-memory kills counted for this process. |

Errors follow the tables: a failed start, a failed database migration, a storage key that could not be issued. With Tailscale or public hostnames on, their state is listed too.

`organismctl app show shop` prints one app in detail, and `--json` on either command prints everything the API returns.

### Health

The daemon asks each process whether it is ready once a second.

| State | Meaning |
| --- | --- |
| `starting` | Running, not checked yet. |
| `ready` | The last check passed. |
| `not ready` | Running, but the last check failed. |
| `restarting in ...` | It exited, and the daemon is waiting before it starts it again. |
| `exited` | It stopped and no restart is pending. |

The check asks workerd whether it can serve. It does not call your code. A worker that answers every request with a `500` is still `ready`. A process that is `not ready` is not restarted either; only one that exits is.

To know whether an app really works, request one of its URLs from an uptime monitor. That also covers the network, the certificate and the tunnel.

## The API

The same information is available over HTTP on `api.listen`. Create a read-only token for monitoring:

```sh
organismctl token create --name monitoring --observer
```

| Request | Returns |
| --- | --- |
| `GET /status` | The whole Organism, as JSON. |
| `GET /apps/{name}` | One app. |
| `GET /apps/{name}/workers` | The workers in its last deploy, with their configuration. |
| `GET /events` | A live feed of status. |

```sh
curl -s -H "Authorization: Bearer $TOKEN" http://127.0.0.1:8081/status \
  | jq '.apps[] | select(.converged | not) | .name'
```

This lists apps that need attention, and makes a reasonable alert. Every request needs a token, so there is no unauthenticated health endpoint for a load balancer. There is no Prometheus endpoint.

> An observer token can read worker configuration, including plain variables. Put sensitive values in [secrets](/docs/secrets), which are not part of it.

### Events

`GET /events` streams newline-delimited JSON. Each line is a complete status document, not a description of what changed. You get one on connecting, one after each change, and one at least every 5 seconds.

There is no history. A slow reader skips to the newest line, and a reader that reconnects does not see what it missed. To keep a record of deploys or restarts, store the feed yourself.

## The console

The repository includes a web console in `packages/console`. It is itself an app that runs on Organism. It shows each app's health, memory, workers and bindings, and updates live. It cannot change anything.

Things to know before you deploy it:

- **It has no login.** Anyone who can open its address sees your apps, their workers, and the names of their bindings, variables and secrets. It removes the values. Keep it on your tailnet, and use grants to choose who can reach it.
- **It needs to reach the API.** Set `api.listen` to a specific address, not `0.0.0.0`, and add `"console"` to `sandbox.apiApps`. Otherwise the sandbox blocks the connection.
- **It keeps the token you deploy it with.** Its stack uses one token both to deploy and to read the API afterwards. An observer token is enough to read but cannot deploy, and a deploy token cannot read events. In practice you deploy with an administrator token, and the running console then holds it. Take that into account when you decide who can deploy to that app.
- **Its log panel is empty**, for the reason above.
