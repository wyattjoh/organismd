# Contributing

## Develop

```sh
devenv shell
bun install --cwd packages --frozen-lockfile
lefthook install           # enable repository-owned pre-commit checks
cargo build
cargo test                 # integration tests need devenv's SeaweedFS service
bun run --cwd packages/alchemy format:check
bun run --cwd packages/alchemy lint
bun run --cwd packages/alchemy typecheck
bun run --cwd packages/alchemy test
```

Run `devenv test` to start SeaweedFS and run Rust formatting, Clippy, Oxfmt, Oxlint, type checking, and all tests, including real Alchemy stack tests. Lefthook checks staged Rust and Alchemy files before commits. The daemon and its tests also build and run on macOS, where the daemon needs `sandbox.mode` `none` and the tests pick it on their own, with one further difference: workerd Instances don't die with an organismd that is killed or crashes (macOS has no parent-death signal, so look for leftover `workerd` processes after an interrupted run). `git commit --no-verify` bypasses hooks in an emergency, and `lefthook uninstall` removes the installed shims without removing the configuration. Alternatively, run `devenv up` in one terminal and `cargo test` inside `devenv shell` in another. SeaweedFS replaces MinIO in tests, CI and devenv. On strix, the prod organism fences loopback ports 31000-31255, so run tests with `ORGANISM_TEST_PORT_RANGE=30000-30999`. Read [AGENTS.md](../AGENTS.md) and the relevant [path-scoped rules](../.claude/rules/) before changing code.

## Console

`packages/console` is a public, read-only console. Its `ConsoleLive` Durable Object consumes organismd's authenticated `GET /events` NDJSON stream and broadcasts redacted status and committed App configs over `/api/live` WebSockets. All viewers share one upstream connection; configs are fetched only when an App's committed Workers change. Browser reconnects receive complete snapshots and retain the last data with a reconnecting indicator.

App changes trigger snapshots immediately. organismd samples Instance diagnostics (cgroup memory and CPU, OOM kills, readiness) every five seconds while the feed has subscribers. No browser or Durable Object polls `/status`. The event endpoint is private, like the rest of the daemon API; only the console's existing public schemas cross into the browser.

Upgrade organismd before deploying this console: it requires `/events`. Then, from `packages/console`, set `ORGANISM_URL` and `ORGANISM_API_TOKEN` (an observer token, `organismctl token create --name console --observer`) and run `bun run deploy`; the console answers on its App's service URL, or its Instance's loopback port without Tailscale. The profile or `ORGANISM_URL` selects the deploy-machine endpoint; `ORGANISM_RUNTIME_URL`, when set, selects the Instance-reachable endpoint. The API token remains an App secret. Deployment runs through Varlock using `packages/console/.env.schema`. Keep values or 1Password references and plugin initialization in a gitignored `.env.local`; leave the URL/token pair unset to use an Alchemy profile. Alchemy builds the bound Website during deployment.

For fixture-only development, run `bun run dev`; Vite serves the same WebSocket protocol without a daemon. Open `/?app=sample` to explore the App map above a focused Worker graph. Select a Worker in the map or follow neighbouring Worker links; `?worker=<script>` preserves focus in the URL, and an absent or removed script defaults to the anchor. Single-Worker Apps show their inputs and bindings without a map. Run console checks with `bun run lint`, `bun run typecheck`, and `bun run test`.

## Dependency updates

Renovate runs as the `renovate` bot from `.forgejo/workflows/renovate.yml`, weekly on Mondays at 06:00 UTC and on manual dispatch; its policy is `renovate.json5`. Updates are review-only, with no automerge and no lockfile maintenance.

Checking a box in the bot's open Dependency Dashboard, or in an open bot PR that targets `main`, starts a run only when `wyattjoh` checks it; bot edits never retrigger the job. The job uses the inherited user secrets `RENOVATE_TOKEN` (the bot's PAT) and `RENOVATE_GITHUB_COM_TOKEN` (public GitHub lookups), and the bot needs write access to the repository.

## Provider distribution

`@wyattjoh/organism-alchemy` publishes TypeScript source for Bun consumers, including `src/runtime.ts`, which the Worker builder resolves relative to its own module. The package pins its Alchemy and Effect dependencies; consumers must keep their Effect overrides aligned. Configure the `@wyattjoh` scope to use `https://git.trex-neon.ts.net/api/packages/wyattjoh/npm/` and supply a package-read credential for private installs. Do not commit registry credentials.

Pushes to `main` run [Release Alchemy](../.forgejo/workflows/release.yml) using the Forgejo-aware fork of release-please, pinned to a full commit in `wyattjoh/release-please` (not the GitHub-only upstream Action or the public npm package). Releasable Conventional Commits affecting `packages/alchemy` open or update a version/changelog PR. Merge that PR to create an `organism-alchemy-v<version>` release and publish its exact tagged source after formatting, lint, typecheck, unit tests, and a pack dry run. Only Alchemy is released; the private workspace and console are excluded. Breaking changes stay below 1.0 until deliberately promoted. The bootstrap SHA excludes history before this branch's package-distribution work.

Configure these repository Actions secrets before enabling releases:

- `RELEASE_PLEASE_TOKEN`: a Forgejo token able to read the private `wyattjoh/release-please` fork and read/write this repository's branches, tags, releases, PRs, issues, labels, and comments. The fork's exact least-privilege scope matrix is not independently verified; verify access with the bot identity and branch protection settings.
- `NPM_TOKEN`: a Forgejo credential with package read/write access for owner `wyattjoh`. The workflow creates an ephemeral `packages/.npmrc` (Bun reads the workspace root's, not the package's) referencing this environment variable and removes it on exit; no token is committed.
- `DEVENV_AGENTS_TOKEN`: the existing optional CI credential for the private devenv input, if required by your runner.

`publishConfig.registry` targets Forgejo rather than public npm. Already-published versions are skipped; registry authentication, transport, and server errors fail the job rather than being treated as a missing version. If publication fails after a release is created, rerun the workflow (or use `workflow_dispatch` on `main`) before merging another release PR. The publish job checks out the release tag's source but runs the publication scripts from the workflow's own commit, so a fix to them on `main` applies to an existing release. Never overwrite a published version. Publishing and a clean authenticated install must succeed before a consumer switches from its local provider link to the registry version.

## Agent skills

- [`skills/setup-organism`](../skills/setup-organism/SKILL.md) provides `/setup-organism` (Codex: `$setup-organism`), an opt-in setup workflow that inventories an Alchemy project's Cloudflare dependencies, proposes compatible provider swaps, and configures the approved target without deploying or migrating data.
- [`skills/organismd`](../skills/organismd/SKILL.md) guides agents through deploying an App, including local provider integration, plan approval, verifying the App at its URL, and safe recovery. Its bundled references cover daemon prerequisites and optional features.

The website serves the same files: `bunx skills add https://organismd.dev` installs them once it is deployed. [`website/`](../website/README.md) holds its source, and `.forgejo/workflows/website.yml` deploys it.

Install or load these directories using your agent harness's skill support; setup uses the companion `organismd` skill for provider constraints.
