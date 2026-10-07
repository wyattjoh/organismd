---
paths:
  - "src/tailscale.rs"
  - "src/daemon.rs"
  - "src/supervisor.rs"
  - "src/supervisor/status.rs"
  - "tests/tailscale.rs"
  - "tests/harness/tailscale.rs"
  - "tests/fixtures/fake-tailscaled.ts"
---

# Tailscale

Keep organismd's tailnet node private to the Organism, inside the Bucket lease, and out of reach of the client secret. Read ADR 0009 (`docs/adr/0009-managed-tailscaled.md`) before changing how the node is run or joined.

`src/tailscale.rs` is the only module that runs or talks to `tailscaled`, as `src/celld.rs` is for celld. Enable it with the config's `tailscale` section (`hostname`, `tags`, `serviceTags`, and `apiUrl`, which only tests change); unset, organismd needs no `tailscaled` and status reports `"tailscale": {"enabled": false, …}`.

- **Credential.** Read the OAuth client secret only from `ORGANISM_TAILSCALE_CLIENT_SECRET` (`tailscale::secret_from_env`), keep it in `tailscale::Secret` (redacted `Debug`), and use it only for `POST /api/v2/oauth/token` with the `client_secret` form field alone. Never pass it to `tailscaled`: the daemon rejects a `tskey-client-…` auth key, so mint a single-use, pre-authorized, non-ephemeral key carrying `tailscale.tags` with `POST /api/v2/tailnet/-/keys`. Never log, store or report a secret or minted key.
- **Startup refusals** happen in `daemon::run` before the Bucket lease is taken: a missing secret (naming the variable), a `tailscaled --version` below 1.94 (`MIN_VERSION`), and a socket path over `sun_path` (`tailscale::socket_path`, naming the path).
- **Process.** Spawn `tailscaled --tun=userspace-networking --statedir=<dataDir>/tailscale --socket=<socket> --port=0 --no-logs-no-support` from a cleared environment (`celld::INHERITED_ENV` minus `HOME`) with `HOME` set to the state directory. The socket is `$XDG_RUNTIME_DIR/organism-<hash>.sock`, else `/tmp/organism-<hash>.sock`, hashed from the data directory; refuse it, before spawning and before every LocalAPI call, unless it is a socket owned by organismd's uid. Every LocalAPI request names `Host: local-tailscaled.sock`.
- **Join.** Read `GET /localapi/v0/status` until `BackendState` leaves `NoState`. `Running` or `Starting` needs nothing (persisted state, no key). `NeedsLogin` mints a key, then `POST /localapi/v0/start` with `{AuthKey, UpdatePrefs: {WantRunning, Hostname, AdvertiseTags}}` and `POST /localapi/v0/login-interactive` (`start` alone stays `NeedsLogin`). Wait for `Running`; retry a failed join with `supervisor::backoff::Backoff`, keeping the latest error for status. A node that a later reconcile finds `NeedsLogin` or `Stopped` while `tailscaled` keeps running joins again the same way (`Tailscaled::maintain`).
- **Services.** Every live App gets a Tailscale Service, `svc:<app>`. `Supervisor::publish_services` hands the live Apps, each with its own `tailscale.tags` if it sets any (`tailscale::Apps`), to `Tailscaled::set_services` (a watch channel) after a create, a restore, a `PATCH`, and each delete transition; call it without the `apps` lock. An App's `tailscale.tags` (`app::AppTailscale`) live in its Registry record; `App::validated` refuses an empty list or a value that isn't `tag:name` (`config::valid_tag`), naming it, and `Supervisor::check_tailscale` refuses them on create and `PATCH` when the Organism has no Tailscale. A tag change only redefines the service; it never restarts a Node. A redefinition that fails keeps the service as it was, still served and advertised. The watch starts `None`, and `Tailscaled::keep_services` touches nothing until the first set arrives after restore, so a restart never mistakes "not restored yet" for "no Apps" and drops the services the node still serves. `Tailscaled::reconcile` then runs on every change, after every join, every 30 s, and with `Backoff` after a failure. A 401 from the Tailscale API drops the cached access token so the next call fetches a new one. Each pass, in order: define each App's service not yet defined since the join, or defined with other tags, with `PUT /api/v2/tailnet/-/services/svc:<app>` (`ports: ["tcp:443"]`, the App's own `tailscale.tags` or else `serviceTags`, and the ownership marker `organismd: Organism <id>, App <name>` as its `comment`), after a `GET` that leaves alone a service whose `comment` isn't that marker; `PATCH /localapi/v0/prefs` `{AdvertiseServices, AdvertiseServicesSet: true}` to stop advertising what is going; `POST /localapi/v0/serve-config` with `If-Match` set to the read `Etag`, holding exactly the defined services (`TCP{443:{HTTPS:true}}` and `Web["<app>.<suffix>:443"].Handlers["/"].Proxy = "http://<Ingress>"`); then advertise exactly the defined services. Never advertise or serve a service before its definition succeeds: advertising an undefined service doesn't create it, and the node doesn't notice a later definition. Write only what differs, and leave nothing else in the serve config or `AdvertiseServices`. A failed definition fails the pass after the rest are applied, so it is retried.
- **Routing.** `Supervisor::route` sends `<app>.<MagicDNS suffix>` (`Tailscaled::service_app`, matched without a port, as Serve sends it) to that App when it is live and never to another, whatever Hosts other Apps declare; a deleting App's service name routes nowhere. Other Hosts route as before.
- **Lease.** `daemon::serve` starts `Tailscaled` after the lease is taken, kills it with every Node when the fence fires (`Tailscaled::kill`, with no drain), and stops it only after `supervisor.shutdown()` drains the Nodes on a clean stop (`Tailscaled::stop`, SIGTERM then SIGKILL after 10 s, or at once should the fence fire meanwhile). A `tailscaled` that exits on its own starts again with the Nodes' `Backoff`.
- **Status.** `Supervisor::status` reads the node from LocalAPI at request time (2 s bound) into `TailscaleView`: `state`, `dnsName`, `magicDnsSuffix` (kept from the last good read), `tags`, `pid`, `restarts` and `error`. `organismctl status` prints a `Tailscale:` line only when enabled.

## Tests

`tests/tailscale.rs` never reaches a tailnet. `FakeTailscaled::new(version)` (`tests/harness/tailscale.rs`) writes a `tailscaled` wrapper that runs `tests/fixtures/fake-tailscaled.ts` with Bun: it serves the LocalAPI calls above (and `logout`) on `--socket`, persists its node in `--statedir` and its serve config and advertised services in `--statedir`'s `fake-serving.json` (a test may rewrite it between runs), refuses a `tskey-client-` key or a serve config whose `If-Match` is stale, and logs every spawn (args, `HOME`, environment keys) and mutating call as JSON lines read through `events()`; `serve-config` and `advertise` events carry a wall-clock `at` in milliseconds. Put it first on organismd's `PATH` with `fake.path()`. `FakeTailscaleApi::start()` serves the token, key and service endpoints, records each request (`defines()` with the same `at`, to order a definition before the serve and advertise it gates), can `fail_keys(n)` and `fail_defines(n)`, and `put_service` defines one as someone else would. Pass `DaemonConfig::tailscale` for the config section and `DaemonConfig::data_dir` to keep node state across a daemon restart, and set `XDG_RUNTIME_DIR` to a test temp dir so sockets don't land in `/tmp`.

```rust
let fake = FakeTailscaled::new("1.102.4");
let api = FakeTailscaleApi::start();
let daemon = harness.daemon_with(&bucket, DaemonConfig {
    tailscale: Some(json!({ "tags": ["tag:organism"], "apiUrl": api.url })),
    env: vec![("PATH".into(), fake.path()), ("ORGANISM_TAILSCALE_CLIENT_SECRET".into(), CLIENT_SECRET.into())],
    ..DaemonConfig::default()
});
```
