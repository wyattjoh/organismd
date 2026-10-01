---
paths:
  - "tests/**"
  - "packages/alchemy/test/stack/**"
  - "devenv.nix"
  - "devenv.yaml"
---

# Integration Tests

Exercise organismd via its API or bucket-visible outcomes, not its internals. Follow the harness and service constraints below when changing integration tests.

```sh
cargo test --test alchemy_stacks -- --nocapture # stream stack-test progress against a real organismd
```

## Integration tests

Integration tests live in `tests/` and share the harness in `tests/harness/`. They need the devenv MinIO service, so run them one of two ways:

- `devenv test` starts MinIO, runs the fmt check, clippy and every test, then stops MinIO. It runs Rust tests with `--test-threads=1` so simultaneous organismd/celld processes cannot exhaust the Forgejo runner's shared memory budget.
- For a faster loop, run `devenv up` in one terminal and `cargo test` inside `devenv shell` in another.

`Harness::start()` connects to MinIO through `MINIO_PORT` and the `MINIO_ROOT_*` variables (never assume a fixed port). Every `mc` call from the harness gets its own temporary `MINIO_CLIENT_CONFIG_DIR` and defines its alias through `MC_HOST_local`, because devenv's `mc` wrapper rewrites a shared `config.json` on each call and parallel tests would otherwise read each other's half-written file. `Harness::bucket()` creates a bucket unique to the test and deletes it with its contents when dropped. `Harness::daemon(&bucket)` starts a real `organismctl daemon` on that bucket with its own config, socket and data directory, and `Daemon::request` talks to its API over the Unix socket; dropping it stops the daemon with SIGTERM. `DaemonConfig::api_token` also serves the API on a loopback TCP port, which `Daemon::remote_request` reaches with or without a bearer token. `Harness::proxy()` puts a TCP proxy in front of MinIO; pass its endpoint in `DaemonConfig` and `stall()` it to make organismd's storage requests hang, `hold_matching` one key's requests, or `refuse_matching` them with a 403. `DaemonConfig::secrets_listen` pins the broker's address, which a restarted daemon needs because Deployments carry the broker's URL. Tests exercise organismd only through its HTTP API or bucket-visible outcomes, never internal modules.

Each checkout gets its own MinIO ports so several worktrees can run `devenv test` or `devenv up` at once. `devenv.nix` derives the API port from the checkout path (an even port in 20000-32764, below Linux's ephemeral range so no client can connect to itself on it) and gives the console the next one; set `ORGANISM_MINIO_PORT` before entering the shell to pick the API port yourself. The MinIO service, `MINIO_PORT`/`MINIO_CONSOLE_PORT`, the `local` alias of the `mc` wrapper and the harness all use exactly those ports, including a shell opened before MinIO started. The ports are strict: devenv's port allocator never moves them, so if either is taken MinIO refuses to start, `devenv up`/`devenv test` fail, and the error names the port and asks you to set `ORGANISM_MINIO_PORT`.

MinIO is not a celld-qualified backend. Record behavior that differs from qualified backends as a known gap instead of working around it. nixpkgs also flags MinIO insecure because upstream stopped maintaining it; `devenv.yaml` permits that one version for local testing only.

The Alchemy stack tests (seam 2) live in `packages/alchemy/test/stack/` and run through `tests/alchemy_stacks.rs`, which installs the package, starts organismd with its TCP API and a secret broker on a test bucket, and runs `bun test test/stack` with `ORGANISM_URL`, `ORGANISM_API_TOKEN`, the Ingress address and the bucket's S3 details in the environment. Each test writes a stack into its own directory under `packages/alchemy/.stacks/` with a fresh stage and its state in the Organism through `Organism.state()` (a second directory on the same stage stands in for another machine), runs the real `alchemy` CLI there with no Cloudflare credentials, asserts through the API, Ingress and the bucket, and destroys the stack. `holdingProxy()` holds every Commit by default so a deploy stays mid-flight with its Stack lease held (and drops a held request whose client gave up); its `hold`, `holdResponse` and `stall` routes also hold a response after organismd acted or never answer, such as a renewal. `startDeploy().kill()` SIGKILLs the whole CLI process tree as a crash would (Alchemy's `bin/cli.js` launcher runs the CLI as a child), and `interrupt()` sends SIGINT, which the launcher forwards. `bun run test:stack` on its own fails fast because it needs that environment. `test/stack/containers.test.ts` skips its deploys, printing `SKIPPED`, when `docker info` reaches no engine, and skips only its serving assertions when the App's Node logs the known fence segfault, read from organismd's log, which `DaemonConfig::log_file` mirrors to `ORGANISM_TEST_DAEMON_LOG`; its plan-time refusals always run. `devenv test` runs the stack test separately with `--nocapture` so Bun's progress and `SKIPPED` lines stream instead of appearing only after the suite finishes; it skips that test in the preceding `cargo test` to avoid running it twice. Set `ORGANISM_STACK_TESTS` to some test files (such as `test/stack/bindings.test.ts`) to run only those.

`tests/containers.rs` covers containers. Its tests that start containers first run `docker info` and, when no engine answers, print `SKIPPED <test>: no container engine is reachable` and pass; the one serving two Apps' containers also skips, naming the Node's log line, when that App's Node logs the known fence failure (the fence container's exit 139 segfault, the nftables gap above), and fails on any other fence error. They use a public registry image, so they need network access, and App names unique to the run, because celld names containers by Node id on the shared engine. `DaemonConfig::containers` and `DaemonConfig::deploy_timeout_seconds` set the config's `containers` section and `celld.deployTimeoutSeconds`; a fake engine CLI given as `containers.cli` checks that a timed-out deploy leaves none of its processes running.
