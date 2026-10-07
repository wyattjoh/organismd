---
paths:
  - "src/tailscale.rs"
  - "src/daemon.rs"
  - "src/supervisor/status.rs"
  - "tests/tailscale.rs"
  - "tests/harness/tailscale.rs"
  - "tests/fixtures/fake-tailscaled.ts"
---

# Tailscale

Keep organismd's tailnet node private to the Organism, inside the Bucket lease, and out of reach of the client secret. Read ADR 0009 (`docs/adr/0009-managed-tailscaled.md`) before changing how the node is run or joined.

`src/tailscale.rs` is the only module that runs or talks to `tailscaled`, as `src/celld.rs` is for celld. Enable it with the config's `tailscale` section (`hostname`, `tags`, and `apiUrl`, which only tests change); unset, organismd needs no `tailscaled` and status reports `"tailscale": {"enabled": false, …}`.

- **Credential.** Read the OAuth client secret only from `ORGANISM_TAILSCALE_CLIENT_SECRET` (`tailscale::secret_from_env`), keep it in `tailscale::Secret` (redacted `Debug`), and use it only for `POST /api/v2/oauth/token` with the `client_secret` form field alone. Never pass it to `tailscaled`: the daemon rejects a `tskey-client-…` auth key, so mint a single-use, pre-authorized, non-ephemeral key carrying `tailscale.tags` with `POST /api/v2/tailnet/-/keys`. Never log, store or report a secret or minted key.
- **Startup refusals** happen in `daemon::run` before the Bucket lease is taken: a missing secret (naming the variable), a `tailscaled --version` below 1.94 (`MIN_VERSION`), and a socket path over `sun_path` (`tailscale::socket_path`, naming the path).
- **Process.** Spawn `tailscaled --tun=userspace-networking --statedir=<dataDir>/tailscale --socket=<socket> --port=0 --no-logs-no-support` from a cleared environment (`celld::INHERITED_ENV` minus `HOME`) with `HOME` set to the state directory. The socket is `$XDG_RUNTIME_DIR/organism-<hash>.sock`, else `/tmp/organism-<hash>.sock`, hashed from the data directory; refuse it, before spawning and before every LocalAPI call, unless it is a socket owned by organismd's uid. Every LocalAPI request names `Host: local-tailscaled.sock`.
- **Join.** Read `GET /localapi/v0/status` until `BackendState` leaves `NoState`. `Running` or `Starting` needs nothing (persisted state, no key). `NeedsLogin` mints a key, then `POST /localapi/v0/start` with `{AuthKey, UpdatePrefs: {WantRunning, Hostname, AdvertiseTags}}` and `POST /localapi/v0/login-interactive` (`start` alone stays `NeedsLogin`). Wait for `Running`; retry a failed join with `supervisor::backoff::Backoff`, keeping the latest error for status.
- **Lease.** `daemon::serve` starts `Tailscaled` after the lease is taken, kills it with every Node when the fence fires (`Tailscaled::kill`, with no drain), and stops it only after `supervisor.shutdown()` drains the Nodes on a clean stop (`Tailscaled::stop`, SIGTERM then SIGKILL after 10 s). A `tailscaled` that exits on its own starts again with the Nodes' `Backoff`.
- **Status.** `Supervisor::status` reads the node from LocalAPI at request time (2 s bound) into `TailscaleView`: `state`, `dnsName`, `magicDnsSuffix` (kept from the last good read), `tags`, `pid`, `restarts` and `error`. `organismctl status` prints a `Tailscale:` line only when enabled.

## Tests

`tests/tailscale.rs` never reaches a tailnet. `FakeTailscaled::new(version)` (`tests/harness/tailscale.rs`) writes a `tailscaled` wrapper that runs `tests/fixtures/fake-tailscaled.ts` with Bun: it serves the LocalAPI calls above on `--socket`, persists its node in `--statedir`, refuses a `tskey-client-` key, and logs every spawn (args, `HOME`, environment keys) and call as JSON lines read through `events()`. Put it first on organismd's `PATH` with `fake.path()`. `FakeTailscaleApi::start()` serves the token and key endpoints, records each request, and can `fail_keys(n)`. Pass `DaemonConfig::tailscale` for the config section and `DaemonConfig::data_dir` to keep node state across a daemon restart, and set `XDG_RUNTIME_DIR` to a test temp dir so sockets don't land in `/tmp`.

```rust
let fake = FakeTailscaled::new("1.102.4");
let api = FakeTailscaleApi::start();
let daemon = harness.daemon_with(&bucket, DaemonConfig {
    tailscale: Some(json!({ "tags": ["tag:organism"], "apiUrl": api.url })),
    env: vec![("PATH".into(), fake.path()), ("ORGANISM_TAILSCALE_CLIENT_SECRET".into(), CLIENT_SECRET.into())],
    ..DaemonConfig::default()
});
```
