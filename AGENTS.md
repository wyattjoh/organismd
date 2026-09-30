# AGENTS.md

Guidance for coding agents working in this repository. `CLAUDE.md` is a symlink to this file.

## Commands

```sh
devenv shell          # enter the pinned Rust/tooling environment
devenv test           # fmt check, clippy, and tests in that environment
cargo build
cargo test
```

The devenv shell provides the pinned celld (packaged from its release binary in `nix/celld.nix`), Bun for the Alchemy package, and MinIO with its `mc` client.

## Integration tests

Integration tests live in `tests/` and share the harness in `tests/harness/`. They need the devenv MinIO service, so run them one of two ways:

- `devenv test` starts MinIO, runs the fmt check, clippy and every test, then stops MinIO.
- For a faster loop, run `devenv up` in one terminal and `cargo test` inside `devenv shell` in another.

`Harness::start()` connects to MinIO through `MINIO_PORT` and the `MINIO_ROOT_*` variables (never assume a fixed port). Every `mc` call from the harness gets its own temporary `MINIO_CLIENT_CONFIG_DIR` and defines its alias through `MC_HOST_local`, because devenv's `mc` wrapper rewrites a shared `config.json` on each call and parallel tests would otherwise read each other's half-written file. `Harness::bucket()` creates a bucket unique to the test and deletes it with its contents when dropped. `Harness::daemon(&bucket)` starts a real `organismctl daemon` on that bucket with its own config, socket and data directory, and `Daemon::request` talks to its API over the Unix socket; dropping it stops the daemon with SIGTERM. `DaemonConfig::api_token` also serves the API on a loopback TCP port, which `Daemon::remote_request` reaches with or without a bearer token. `Harness::proxy()` puts a TCP proxy in front of MinIO; pass its endpoint in `DaemonConfig` and `stall()` it to make organismd's storage requests hang. Tests exercise organismd only through its HTTP API or bucket-visible outcomes, never internal modules.

Each checkout gets its own MinIO ports so several worktrees can run `devenv test` or `devenv up` at once. `devenv.nix` derives the API port from the checkout path (an even port in 20000-39998) and gives the console the next one; set `ORGANISM_MINIO_PORT` before entering the shell to pick the API port yourself. The MinIO service, `MINIO_PORT`/`MINIO_CONSOLE_PORT`, the `local` alias of the `mc` wrapper and the harness all use exactly those ports, including a shell opened before MinIO started. The ports are strict: devenv's port allocator never moves them, so if either is taken MinIO refuses to start, `devenv up`/`devenv test` fail, and the error names the port and asks you to set `ORGANISM_MINIO_PORT`.

MinIO is not a celld-qualified backend. Record behavior that differs from qualified backends as a known gap instead of working around it. nixpkgs also flags MinIO insecure because upstream stopped maintaining it; `devenv.yaml` permits that one version for local testing only.

Bumping celld means updating the version and hashes in `nix/celld.nix`, `CELLD_VERSION` in `tests/harness/mod.rs`, and the reference submodule together.

## Architecture

`organismctl` is an orchestrator for [celld](https://github.com/denoland/celld) (self-hosted, distributed Durable Objects) that makes it easy to run more than one application at once.

organismd runs as `organismctl daemon --config <file.jsonc>` with bucket credentials in `AWS_ACCESS_KEY_ID`/`AWS_SECRET_ACCESS_KEY`. `src/celld.rs` is the only module that invokes celld; `src/supervisor.rs` owns the Apps and their Nodes, and `src/supervisor/commit.rs` stages Artifacts (`src/artifact.rs`, stored under `_organism/artifacts/`) and Commits them with `celld deploy`; `src/ingress.rs` routes requests to Apps by Host on `ingress.listen`; `src/api.rs` is the HTTP/JSON API served on the Unix socket, by default `$XDG_RUNTIME_DIR/organism/organismd.sock`, else `$XDG_STATE_HOME/organism/run/organismd.sock`; its directory must be private (0700) and owned by the daemon's user. When `api.listen` is set, the same API is also served over TCP, and every request there needs the bearer token from `ORGANISM_API_TOKEN` in the daemon's environment. `POST /apps/{name}/celld` runs a celld operator command (`cell`, `diagnose`, `kv`, `queue`, `r2`) against the App's Fleet, with an allowlisted environment and no file arguments, and streams NDJSON frames (`stdout`/`stderr` as base64, then `exit`); `organismctl celld <app> -- <args>` is its client.

`src/registry.rs` keeps one record per App under `_organism/apps/` in the bucket, written on every App change and restored when organismd starts; a delete first turns the record into a tombstone, which a restarted daemon finishes deleting instead of restoring. `src/lease.rs` holds the Bucket lease at `_organism/lease.json` with If-Match conditional writes. organismd renews it every third of `lease.ttlSeconds` (default 30) from the moment it takes it, and fences itself by its monotonic clock a clock-skew margin (a sixth of the TTL) before expiry, killing every Node at once when the lease is lost. Losing it cancels the lease's fence token, which restore, serving, and the shutdown drain all watch; every bucket write (Registry records, Artifacts, Prefix delete batches, and the `celld deploy` of a Commit) runs under `lease::guard` through the fenced `Bucket`, so none lands once the fence fires. A Registry record also keeps the App's last committed Version. Another daemon refuses to start until that margin past the recorded expiry; a clean stop releases the lease for immediate takeover.

Use the vocabulary in `CONTEXT.md` (App, Node, Prefix, Artifact, Commit, …) in code, docs, and discussion. Architectural decisions and their rationale live in `docs/adr/`; read them before changing how Apps are isolated, deployed, or configured.

## Dependencies

### Dependency References

| Dependency | Version | Path                         |
| ---------- | ------- | ---------------------------- |
| celld      | 0.6.0   | `.claude/references/celld/` |
