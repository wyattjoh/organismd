# AGENTS.md

Guidance for coding agents working in this repository. `CLAUDE.md` is a symlink to this file.

## Commands

```sh
devenv shell          # enter the pinned Rust/tooling environment
devenv test           # fmt check, clippy, the Alchemy package's checks, and every test
cargo build
cargo test

# The Alchemy provider package, in packages/alchemy
bun install --cwd packages/alchemy --frozen-lockfile
bun run --cwd packages/alchemy lint        # biome check
bun run --cwd packages/alchemy typecheck   # tsc
bun run --cwd packages/alchemy test        # unit tests, no daemon needed
cargo test --test alchemy_stacks           # stack tests against a real organismd
```

The devenv shell provides the pinned celld (packaged from its release binary in `nix/celld.nix`), Bun and Biome for the Alchemy package, and MinIO with its `mc` client.

## Integration tests

Integration tests live in `tests/` and share the harness in `tests/harness/`. They need the devenv MinIO service, so run them one of two ways:

- `devenv test` starts MinIO, runs the fmt check, clippy and every test, then stops MinIO.
- For a faster loop, run `devenv up` in one terminal and `cargo test` inside `devenv shell` in another.

`Harness::start()` connects to MinIO through `MINIO_PORT` and the `MINIO_ROOT_*` variables (never assume a fixed port). Every `mc` call from the harness gets its own temporary `MINIO_CLIENT_CONFIG_DIR` and defines its alias through `MC_HOST_local`, because devenv's `mc` wrapper rewrites a shared `config.json` on each call and parallel tests would otherwise read each other's half-written file. `Harness::bucket()` creates a bucket unique to the test and deletes it with its contents when dropped. `Harness::daemon(&bucket)` starts a real `organismctl daemon` on that bucket with its own config, socket and data directory, and `Daemon::request` talks to its API over the Unix socket; dropping it stops the daemon with SIGTERM. `DaemonConfig::api_token` also serves the API on a loopback TCP port, which `Daemon::remote_request` reaches with or without a bearer token. `Harness::proxy()` puts a TCP proxy in front of MinIO; pass its endpoint in `DaemonConfig` and `stall()` it to make organismd's storage requests hang. Tests exercise organismd only through its HTTP API or bucket-visible outcomes, never internal modules.

Each checkout gets its own MinIO ports so several worktrees can run `devenv test` or `devenv up` at once. `devenv.nix` derives the API port from the checkout path (an even port in 20000-32764, below Linux's ephemeral range so no client can connect to itself on it) and gives the console the next one; set `ORGANISM_MINIO_PORT` before entering the shell to pick the API port yourself. The MinIO service, `MINIO_PORT`/`MINIO_CONSOLE_PORT`, the `local` alias of the `mc` wrapper and the harness all use exactly those ports, including a shell opened before MinIO started. The ports are strict: devenv's port allocator never moves them, so if either is taken MinIO refuses to start, `devenv up`/`devenv test` fail, and the error names the port and asks you to set `ORGANISM_MINIO_PORT`.

MinIO is not a celld-qualified backend. Record behavior that differs from qualified backends as a known gap instead of working around it. nixpkgs also flags MinIO insecure because upstream stopped maintaining it; `devenv.yaml` permits that one version for local testing only.

The Alchemy stack tests (seam 2) live in `packages/alchemy/test/stack/` and run through `tests/alchemy_stacks.rs`, which installs the package, starts organismd with its TCP API on a test bucket, and runs `bun test test/stack` with `ORGANISM_URL`, `ORGANISM_API_TOKEN`, the Ingress address and the bucket's S3 details in the environment. Each test writes a stack into its own directory under `packages/alchemy/.stacks/` with a fresh stage and `Alchemy.localState()`, runs the real `alchemy` CLI there with no Cloudflare credentials, asserts through the API, Ingress and the bucket, and destroys the stack. `bun run test:stack` on its own fails fast because it needs that environment. Set `ORGANISM_STACK_TESTS` to some test files (such as `test/stack/bindings.test.ts`) to run only those.

Bumping celld means updating the version and hashes in `nix/celld.nix`, `CELLD_VERSION` in `tests/harness/mod.rs`, and the reference submodule together.

## Architecture

`organismctl` is an orchestrator for [celld](https://github.com/denoland/celld) (self-hosted, distributed Durable Objects) that makes it easy to run more than one application at once.

organismd runs as `organismctl daemon --config <file.jsonc>` with bucket credentials in `AWS_ACCESS_KEY_ID`/`AWS_SECRET_ACCESS_KEY`. `src/celld.rs` is the only module that invokes celld; `src/supervisor.rs` owns the Apps and their Nodes, and `src/supervisor/commit.rs` stages Artifacts (`src/artifact.rs`, stored under `_organism/artifacts/`) and Commits them with `celld deploy`; `src/ingress.rs` routes requests to Apps by Host on `ingress.listen`; `src/api.rs` is the HTTP/JSON API served on the Unix socket, by default `$XDG_RUNTIME_DIR/organism/organismd.sock`, else `$XDG_STATE_HOME/organism/run/organismd.sock`; its directory must be private (0700) and owned by the daemon's user. When `api.listen` is set, the same API is also served over TCP, and every request there needs the bearer token from `ORGANISM_API_TOKEN` in the daemon's environment. `POST /apps/{name}/celld` runs a celld operator command (`cell`, `diagnose`, `kv`, `queue`, `r2`) against the App's Fleet, with an allowlisted environment and no file arguments, and streams NDJSON frames (`stdout`/`stderr` as base64, then `exit`); `organismctl celld <app> -- <args>` is its client.

The supervisor restarts a Node that exits on its own: a crash waits out a backoff from 1s doubling to 60s, reset after 60s of uptime (`src/supervisor/backoff.rs`); exit 3 (fenced) and 75 (credential re-exec) restart after a fixed 250ms without counting as crashes. `PATCH /apps/{name}` changes a running App's `hosts`, `nodes`, `memoryMb`, `placementWeight` (`null` clears a limit), or `env` (replaced whole); `src/supervisor/change.rs` writes the Registry record, then starts missing Nodes, drains surplus ones, and replaces each Node whose own settings changed, whose explicit or just-changed limit differs in either direction, or whose automatic share shrank, one at a time, waiting for each new Node's health once the App has a Deployment. `celld::Shutdown` picks how a Node drains: `Handoff` (plain `POST /shutdown`) hands its cells' ownership to the rest of the Fleet and is used for scale-down and multi-Node rolls; `Preserve` (`?handoff=preserve`) keeps ownership for a Node that starts again as itself, used for a single-Node roll, a daemon stop, and a delete. A handoff can catch one in-flight Durable Object write mid-proof, which celld answers with a fail-closed 500 `DurabilityUnproven` whose write may have landed (a known gap, seen on MinIO). `memoryMb` and `placementWeight` are per Node and set `CELLD_MAX_RSS_MB` and `CELLD_PLACEMENT_WEIGHT`; `src/supervisor/resources.rs` takes explicit limits off the config's `budget` first and gives each App without one an even share of the rest, split between its Nodes, refusing (409) Apps whose explicit limits exceed the budget or leave another App nothing. A change to one App never restarts another: other Apps' Nodes take their new share at their next start or update. `env` keys organism controls (`celld::controlled_env`, every `AWS_` key among them) are refused, and `OTEL_SERVICE_NAME` defaults to the App name.

`src/registry.rs` keeps one record per App under `_organism/apps/` in the bucket, written on every App change and restored when organismd starts; a delete first turns the record into a tombstone, which a restarted daemon finishes deleting instead of restoring. `src/lease.rs` holds the Bucket lease at `_organism/lease.json` with If-Match conditional writes. organismd renews it every third of `lease.ttlSeconds` (default 30) from the moment it takes it, and fences itself by its monotonic clock a clock-skew margin (a sixth of the TTL) before expiry, killing every Node at once when the lease is lost. Losing it cancels the lease's fence token, which restore, serving, and the shutdown drain all watch; every bucket write (Registry records, Artifacts, Prefix delete batches, and the `celld deploy` of a Commit) runs under `lease::guard` through the fenced `Bucket`, so none lands once the fence fires. A Registry record also keeps the App's last committed Version. Another daemon refuses to start until that margin past the recorded expiry; a clean stop releases the lease for immediate takeover.

`packages/alchemy` is the Alchemy provider package (ADR 0003). `Organism.providers()` (`src/providers.ts`) is a provider collection registered under Alchemy's own `Cloudflare.Providers` tag, so stock `Cloudflare.Worker` code type-checks unchanged; live mode reads `ORGANISM_URL` and `ORGANISM_API_TOKEN`, and local mode (`alchemy dev`) delegates to Alchemy's stock workerd provider. The Worker provider (`src/worker.ts`) builds with `src/build.ts` into exactly one module plus wasm (ADR 0004) at plan time too, so a split bundle fails `alchemy plan`; the generated entry of an Effect-native Worker adjusts for two places celld differs from workerd (it gives `process.stdin` no-op event methods, and hides `then` on bridged Durable Object instances, which celld would otherwise await forever), stages it with `POST /artifacts`, and returns synthetic attributes whose `hash.bundle` is the Artifact id. `Organism.App` (`src/app.ts`) creates or updates the App (`POST /apps`, `PATCH /apps/{name}`), Commits the Worker's Artifact, and deletes the App and its Prefix on destroy; its default name is Alchemy's physical name including the instance ID (ADR 0007), and an existing App always keeps the name in its state, so a `renamedFrom` rename never moves its Prefix. Every create sends an opaque `owner` (stack, stage, FQN and instance ID), which organismd keeps in the App's Registry record and returns from `GET /apps/{name}` but never changes after create; the App provider's `read` and its create-conflict path adopt an App only when `owner` matches, which recovers a create whose response was lost for a retry or a destroy, while any other App under a pinned name stays refused. `src/bindings.ts` translates the binding data the stock binding layers record (KV, D1, R2, Queue producers and Durable Object namespaces) into celld's `wrangler.json` shapes, which the Worker's Artifact carries; each hosted Durable Object class gets a `new_sqlite_classes` migration on every Commit, because celld keeps no migration history, and the Worker's `durableObjectNamespaces` attribute records the hosted classes so a later plan can refuse removing one. Alchemy's planner never calls a provider for a new resource whose props wait on another resource's output (its create `read` probe needs resolved props, and a create gets no `diff`), so `src/checks.ts` holds every refusal and each Organism provider's `read` and `diff` sweeps the whole stack with it, skipping only values not resolved yet; a stack whose every Organism resource depends on a non-Organism resource is still refused, but only in reconcile. The Worker provider refuses, naming the binding or class, at plan time and again in reconcile: other binding types, R2 jurisdictions, service `props`, Durable Object renames, deletes, transfers and cross-Worker classes, containers, and `env` (until the Entry wrapper). `src/resources.ts` holds identity-only providers for `Cloudflare.KV.Namespace`, `Cloudflare.D1.Database`, `Cloudflare.Queues.Queue` and `Cloudflare.R2.Bucket`: each id is the resource's name, nothing is written on create, delete is a no-op (the data goes with the App's Prefix), props celld can't honor are refused at plan time, and the plan warns when one resource is bound from more than one App, since each App keeps its own copy. Alchemy and Effect are pre-stable and pinned exactly, with `overrides` holding every `@effect/*` package at the same release. `GET /status` reports the Organism's id (derived from its bucket), which the Worker provider returns as the account id.

`src/state.rs` is the State service: Alchemy stack state under `_organism/state/{stack}/{stage}/` (`resources/{fqn}.json` and `output.json`, each name one percent-encoded path segment) and the Stack lease per stack and stage at `_organism/stack-leases/{stack}/{stage}.json`. `src/api/state.rs` serves it at the paths Alchemy's own HTTP state store uses, so `Organism.state()` maps each StateService method onto one route:

| StateService          | Route                                                            |
| --------------------- | ---------------------------------------------------------------- |
| `getVersion`          | `GET /version` (answers `{"version": 5}`)                        |
| `listStacks`          | `GET /state/stacks`                                              |
| `listStages`          | `GET /state/stacks/{stack}/stages`                               |
| `list`                | `GET /state/stacks/{stack}/stages/{stage}/resources`             |
| `get`                 | `GET /state/stacks/{stack}/stages/{stage}/resources/{fqn}`       |
| `set`                 | `PUT /state/stacks/{stack}/stages/{stage}/resources/{fqn}`       |
| `delete`              | `DELETE /state/stacks/{stack}/stages/{stage}/resources/{fqn}`    |
| `getReplacedResources`| `GET /state/stacks/{stack}/stages/{stage}/replaced-resources`    |
| `getOutput`           | `GET /state/stacks/{stack}/stages/{stage}/output`                |
| `setOutput`           | `PUT /state/stacks/{stack}/stages/{stage}/output`                |
| `deleteStack`         | `DELETE /state/stacks/{stack}[?stage={stage}]`                   |
| Stack lease acquire   | `POST /state/stacks/{stack}/stages/{stage}/lease`                |
| Stack lease renew     | `PUT /state/stacks/{stack}/stages/{stage}/lease`                 |
| Stack lease release   | `DELETE /state/stacks/{stack}/stages/{stage}/lease`              |

The FQN is one URL-encoded segment (`encodeURIComponent`). `get` and `getOutput` answer `null`, never 404, when nothing is stored. `set` and `setOutput` take the JSON value as the body and echo it back. Acquire takes an optional body `{"ttlSeconds": 1..=3600 (default 60), "holder": "…"}` and answers 201 `{"token", "holder", "ttlSeconds", "expiresAt"}` (ms since the epoch), or 409 naming the holder while the lease is live; renew answers the same shape with a new expiry. Renew, release, and every state write (`set`, `delete`, `setOutput`, `deleteStack`) present the token in the `Organism-Stack-Lease` header and get 409 unless it names the stage's live lease; deleting a whole stack needs the token of a live lease on one of its stages, is refused while anyone else leases any of them, and holds off that stack's stage writes and lease acquisitions while it runs (renew and release are never held off). A lease that isn't renewed expires on its own after its TTL. organismd keeps its own view of each stage's lease once read from the bucket (it is the bucket's only writer): acquire, renew and release are serialized per stage, a rival acquire is refused from that view without waiting, and state writes never block them. State writes are conditional (If-Match / If-None-Match on the object) and watch their lease while they run, following renewals, and are abandoned once it expires, is released, or changes hands.

Use the vocabulary in `CONTEXT.md` (App, Node, Prefix, Artifact, Commit, …) in code, docs, and discussion. Architectural decisions and their rationale live in `docs/adr/`; read them before changing how Apps are isolated, deployed, or configured.

## Dependencies

### Dependency References

| Dependency | Version | Path                         |
| ---------- | ------- | ---------------------------- |
| celld      | 0.6.0   | `.claude/references/celld/` |
