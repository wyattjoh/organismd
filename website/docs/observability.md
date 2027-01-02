# Observability

Organism shows whether each app is running, which version it serves and how much memory it uses. **It cannot show you your workers' logs yet.**

## Logs

**Worker output is discarded.** `console.log` lines and uncaught exceptions are not recorded anywhere. The `GET /apps/{name}/logs` endpoint exists but stays empty, so the console hides its Logs page. There are no traces or per-request logs either. Requests are only [counted](#request-metrics).

Until then, record what you need yourself:

- Post errors and events to a logging service with `fetch`, inside `ctx.waitUntil` so that it does not delay the response.
- Write events to a [D1](/docs/d1) table and read them with `organismctl`.
- While developing, run the worker locally, where its output goes to your terminal.

### The daemon's own log

```sh
journalctl -u organism -f
```

This shows app restarts, out-of-memory kills, kills of apps that stopped answering, Tailscale changes, and the output of `tailscaled`, `pingap` and `cloudflared`. Pingap's access log covers public traffic only.

If a new version fails to start, the deploy's error includes what workerd printed. For an app with secrets, Organism leaves that text out in case it repeats one.

## Status

```sh
organismctl status
```

```text
APP   VERSION       STORAGE                     CONVERGED
shop  3f9c1b7a2e40  42MiB (measured 12m3s ago)  yes

INSTANCE  PID   PUBLIC  STATE  UPTIME  RESTARTS  MEMORY  CEILING  CPU   OOM
shop/4    8123  20002   ready  2h14m   0         143MiB  1024 MB  1.2%  0

Sandbox: landlock (ABI 9)

Storage credentials: prefix (aws)
```

An instance is one running process of an app. There are briefly two during a deploy.

| Column | Meaning |
| --- | --- |
| `STORAGE` | What the app stores, and how long ago that was measured. |
| `CONVERGED` | The app's process is ready and serves the latest version. |
| `RESTARTS` | Unexpected restarts since this version started. |
| `MEMORY`, `CEILING` | Memory in use, and the limit at which the kernel kills the app. |
| `CPU` | Percent of one core over the last 5 seconds. |
| `OOM` | Out-of-memory kills counted for this process. |

Errors follow the tables. `organismctl app show shop` prints one app in detail, and `--json` on either command prints everything.

Storage is measured about once an hour. It counts the app's own data, not its deploy history, secrets, metrics or the built code that apps share. It reads `unknown` until first measured, within about five minutes of the app's first deploy or of an Organism restart. An app with a [storage warning limit](/docs/cli#storage-warning) shows no warning until then.

### Health

| State | Meaning |
| --- | --- |
| `starting` | Running, not checked yet. |
| `ready` | The last check passed. |
| `not ready` | Running, but the last check failed. After 30 seconds of failures it is [killed and restarted](/docs/resources#cpu). |
<!-- agents -->
| `restarting in ...` | It exited and will start again. |
| `exited` | It stopped and no restart is pending. |
<!-- /agents -->

The check runs once a second and does not call your code, so a worker that answers every request with a `500` is still `ready`. To know whether an app works, request one of its URLs from an uptime monitor.

## The API

The same information is available over HTTP on `api.listen`. Create a read-only token for monitoring:

```sh
organismctl token create --name monitoring --observer
```

> An observer token can read worker configuration, including plain variables. Put sensitive values in [secrets](/docs/secrets).

| Request | Returns |
| --- | --- |
| `GET /status` | The whole Organism, as JSON. |
| `GET /apps/{name}` | One app. |
| `GET /apps/{name}/workers` | The workers in its last deploy, with their configuration. |
| `GET /apps/{name}/deploys` | Its last 50 deploys, newest first. |
| `GET /apps/{name}/metrics` | Its [request counts](#request-metrics), CPU and memory over 24 hours, 7 days or 30 days. |
| `GET /events` | A live feed of status. |

This lists apps that need attention, and makes a reasonable alert:

```sh
curl -s -H "Authorization: Bearer $TOKEN" http://127.0.0.1:8081/status \
  | jq '.apps[] | select(.converged | not) | .name'
```

There is no unauthenticated health endpoint and no Prometheus endpoint.

<!-- agents -->
`GET /events` sends one full status document per line (newline-delimited JSON), after each change and at least every 5 seconds. It keeps no history.
<!-- /agents -->

## Request metrics

`GET /apps/{name}/metrics` returns how many requests each of an app's workers handled: how many failed, how they were triggered, their status classes and how long they took. It covers the last 24 hours minute by minute, or with `?range=7d` or `30d` longer, hour by hour. `?worker=<script>` narrows it to one worker.

What is stored is these numbers and each error's type and cleaned message (see [Errors by type](#errors-by-type)), never a URL, header, body, stack trace or address. organismd saves them to its bucket about every 5 minutes and when it stops, so they survive a restart, and a crash loses at most the last few minutes. Deleting an app removes its own. They are exact only while the app keeps up: a saturated app drops records before they are counted.

Recording is on for every app and costs it something. Measured on x86-64:

| Cost of recording | Small requests | 50 binding calls a request |
| --- | --- | --- |
| CPU per request, steady load | +0.04 ms | +1.4 ms |
| Median latency, steady load | +0.02 ms | +1.5 ms |
| Throughput, flat out | 19% less | 35% less |
| Memory, flat out | +8 MiB | +15 MiB |

An app that makes many binding calls and runs near its [memory limit](/docs/resources) should get more memory, or turn recording off. Set `organism: { recordRequests: false }` on one of its workers, or run `organismctl app update shop --record-requests off` on the host; either starts a new process. The reply above then says `"recording": false`, and still holds what was counted before. The next deploy that changes the app puts back the value the stack declares, on when it declares none, so after the command set it in the stack too.

The same reply has each Instance's CPU and memory, the mean and maximum of each minute, whether or not requests are recorded. It needs cgroup limits: under `limits.mode` `none` there is none.

### Errors by type

The reply also lists the app's errors over the range by type: the exception's name, else why workerd stopped it (such as `exceededCpu`), else `HTTP 5xx`. A name that doesn't look like an error class (letters only, ending in `Error` or `Exception`) shows as `other`.

Admins also get the messages:

```sh
organismctl app errors shop --range 7d
```

**Cleaning messages is best effort.** organismd replaces quoted text, URLs, emails, paths, numbers and identifiers before it stores a message, but it can't know that a bare word is private: `no such user bob` is kept as it is, and so are a host name without `https://`, the middle words of a path with spaces and a password made of one ordinary word. That is why only the Unix socket and admin tokens can read messages; observer tokens, the console and deploy tokens see types and counts. Don't put secrets in error messages. Messages are kept as long as the counts: in daily objects for up to 31 days, longer for an app that is no longer written to. They go when the app is deleted. Stack traces are never stored.

<!-- agents -->
Admin and observer tokens read any App; a deploy token only one its Scope reaches (403). `range` is `24h` (the default), `7d` or `30d`; any other value or parameter is 400, and an unknown App or `worker` 404. Two reads are answered at once, one for each API token (the Unix socket's callers count as one); a read waits up to 10 s for its turn and is then refused with 503 and `Retry-After`. A reply has 30 s to be read, after which it is cut short of its `Content-Length`.

The reply is `{"app", "range", "stepSeconds", "start", "end", "since", "recording": true, "histogram": {"scale": 3, "unit": "us"}, "dropped": {"batches", "exporter"}, "errors": {"types": [{"type", "count"}], "messages": [{"type", "message", "count"}]}, "series": [{"worker", "version", "points": [...]}], "instances": [{"instance", "version", "ceilingMb", "points": [{"t", "cpu": {"mean", "max"}, "memory": {"mean", "max"}}]}]}`. A point is `{"t", "count", "errors", "triggers", "statuses", "duration": {"zero", "buckets": [[i, count]]}}`; times are Unix milliseconds. `stepSeconds` is 60 for `24h` and 3600 for the others, whose points are whole hours. Figures are kept from `since` to `end`: from when organismd began to track the App, or the first figure it holds from before that, no earlier than `start`, at a whole hour for `7d` and `30d`, and null if none are. Time after it without a point had no requests, unless `recording` is false, `unrecorded` or `dropped` says otherwise; organismd does not keep when recording was off earlier in the range. Only time before it is missing. `"unrecorded": true` (left out otherwise) means the running Instance has no export socket although the App is recorded, because organismd could not open one; the next deploy or restart tries again. `"complete": false` (left out otherwise) means stored figures of the range are missing: organismd has not yet loaded them or, over `7d` and `30d`, added them to their days. With `"leftOut": true` some stay missing, because the memory limit kept them out of a `24h` reply or a newer organismd wrote them. A reply too large for all its hours starts `since` at the oldest hour it holds. A missing point means nothing was counted, and zero entries of `triggers` and `statuses` are left out. Triggers are `http`, `service`, `queue`, `cron`, `other`; statuses `1xx` to `5xx` and `none`. An error is an outcome other than `ok`, or a 5xx. Bucket `i` holds durations in (2^(i/8), 2^((i+1)/8)] microseconds, and `zero` those of 0, so histograms merge by adding.

Stored for each App, Worker, Version and minute: those counts and the histogram, and for each App and minute the drops. Beyond 8 Versions in an hour the rest are `other`. All Apps together have about 64 MiB of memory; past it, new figures are refused. The bucket holds at most 25 hourly and 31 daily objects for each App under `_organism/metrics/<app>/`; while the bucket is slow or fails, requests and deploys go on and saving catches up. `dropped.batches` counts the batches not counted in whole or in part, and `dropped.exporter` is true when workerd reported dropping spans in the range or in the hour before it, since it says so at most once an hour; both cover the whole App.

The App setting is `recordRequests` (boolean, default `true`): `POST /apps`, `PATCH /apps/{name}`, a Commit's `settings` and the App's view carry it, and `GET /status` advertises `workerdRecordRequests`. Changing it Rolls the App; the Version stays the same. Off, the Instance has no export socket and its App Config no tracing. **Before rolling organismd back to a release without the setting, turn recording on for every App that turned it off.** An older organismd refuses a record with the field: it logs that it skips it, does not run or list that App (404), and fails a create under its name (500). The App's data stays, and it returns with a newer organismd.

`errors` is the whole App's whatever `worker` names, both lists most first, over the hours that begin in the range. `messages` is there for admins only; for others the key is absent. An hour tells at most 20 types and 50 messages apart, a reply at most 100 of each; the rest are `other` (for messages, one entry of type and message `other`). Errors counted before organismd kept types have none. Only the last exception of an invocation is taken. Cleaning looks at a message's first 1 KiB and keeps 120 characters.

`instances` is the whole App's whatever `worker` names, by the hour for `7d` and `30d`. `instance` is `<app>.<generation>`; `cpu` is a percentage of one core and `memory` bytes (the cgroup's `memory.current`), sampled every 5 s. The two Instances of a Roll have entries of their own. A restart goes on in the same entry unless the Version or Ceiling changed. At most 16 Instances of an App are kept in an hour. Without a cgroup the array is empty, never zeros.
<!-- /agents -->

## The console

The web console in `packages/console` is an app you deploy to Organism. It shows each app's health, memory, workers, bindings and [recent deploys](/docs/deploys) live, and cannot change anything. Each app's Metrics page, and a card on its overview, graph its [request metrics](#request-metrics) and its CPU and memory, refreshed about once a minute. The card covers 24 hours; the page also offers 7 and 30 days, marks each recorded deploy and shades the time before its figures begin. The page also lists the app's errors by type, with counts and never messages; an admin reads those with `organismctl app errors <name>`. Before you deploy it:

- **It has no login.** Anyone who can open its address sees your apps, their workers, the names (not values) of their bindings, variables and secrets, and the commit and repository address of each deploy. Keep it on your tailnet and use grants to choose who can reach it.
- **It needs to reach the API.** Set `api.listen` to a specific address, not `0.0.0.0`, and add `"console"` to `sandbox.apiApps`.
- **It runs on a token of its own.** The first deploy creates an [observer token](/docs/api-tokens) for it, so deploy it the first time with an admin token. Later deploys reuse that token. The token you deploy with stays on your machine. If you cannot use an admin token, set `ORGANISM_RUNTIME_TOKEN` to an observer token on every deploy.
