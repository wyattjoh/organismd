# Contributing

Report bugs and suggest features in [GitHub issues](https://github.com/wyattjoh/organismd/issues/new/choose), and [vulnerabilities privately](../SECURITY.md). For a large change, open an issue before you write it. CI on a pull request from a fork starts once a maintainer approves it. Everyone here follows the [code of conduct](../CODE_OF_CONDUCT.md).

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

Run `devenv test` to start SeaweedFS and run Rust formatting, Clippy, Oxfmt, Oxlint, type checking, and all tests, including real Alchemy stack tests. Lefthook checks staged Rust and Alchemy files before commits. The daemon and its tests also build and run on macOS, where the daemon needs `sandbox.mode` `none` and the tests pick it on their own, with one further difference: workerd Instances don't die with an organismd that is killed or crashes (macOS has no parent-death signal, so look for leftover `workerd` processes after an interrupted run). `git commit --no-verify` bypasses hooks in an emergency, and `lefthook uninstall` removes the installed shims without removing the configuration. Alternatively, run `devenv up` in one terminal and `cargo test` inside `devenv shell` in another. SeaweedFS replaces MinIO in tests, CI and devenv. On a host whose firewall fences loopback ports, run tests with a range it allows, such as `ORGANISM_TEST_PORT_RANGE=30000-30999`. Read [AGENTS.md](../AGENTS.md) and the relevant [path-scoped rules](../.claude/rules/) before changing code.

## Console

`packages/console` is a public, read-only console. Its `ConsoleLive` Durable Object consumes organismd's authenticated `GET /events` NDJSON stream and broadcasts redacted status and committed App configs over `/api/live` WebSockets. All viewers share one upstream connection; configs are fetched only when an App's committed Workers change. Browser reconnects receive complete snapshots and retain the last data with a reconnecting indicator.

App changes trigger snapshots immediately. organismd samples Instance diagnostics (cgroup memory and CPU, OOM kills, readiness) every five seconds while the feed has subscribers. No browser or Durable Object polls `/status`. The event endpoint is private, like the rest of the daemon API; only the console's existing public schemas cross into the browser.

Upgrade organismd before deploying this console: it requires `/events`. Then, from `packages/console`, set `ORGANISM_URL` and `ORGANISM_API_TOKEN` (the deploying token) or use an Alchemy profile, and run `bun run deploy`. The first deploy takes an admin's token, since it mints the observer token the console runs on; the stack keeps that one, so later deploys also work with a deploy token of the `OrganismConsole` stack; the console answers on its App's service URL, or its Instance's loopback port without Tailscale. The profile or `ORGANISM_URL` selects the deploy-machine endpoint; `ORGANISM_RUNTIME_URL`, when set, selects the Instance-reachable endpoint. The console runs on its observer token, an App secret; the deploying token stays on the deploy machine. To rotate the observer token, revoke it (`organismctl token list` names it `OrganismConsole-ConsoleToken-…`) and deploy as an admin. To deploy without ever using an admin's token, set `ORGANISM_RUNTIME_TOKEN` to an observer token (`organismctl token create --name console --observer`) on every deploy; one equal to the deploying token is refused. Deployment runs through Varlock using `packages/console/.env.schema`. Keep values or 1Password references and plugin initialization in a gitignored `.env.local`; leave the URL and deploying token unset to use an Alchemy profile. Alchemy builds the bound Website during deployment.

For fixture-only development, run `bun run dev`; Vite serves the same WebSocket protocol without a daemon. It shows a snapshot frame saved as `packages/console/.scratch/live.json` with the fixtures whose state or shape it may lack, when there is one. Open `/apps/sample` to explore a multi-Worker App. Its Overview starts from the App's entry points; pick a Worker they reach, or open another from a service binding; `?worker=<script>` preserves focus in the URL, and an absent or removed script defaults to the primary Worker. Run console checks with `bun run lint`, `bun run typecheck`, and `bun run test`.

## Dependency updates

Renovate runs as the `renovate` bot from `.forgejo/workflows/renovate.yml`, weekly on Mondays at 06:00 UTC and on manual dispatch; its policy is `renovate.json5`. Updates are review-only, with no automerge and no lockfile maintenance.

Checking a box in the bot's open Dependency Dashboard, or in an open bot PR that targets `main`, starts a run only when `wyattjoh` checks it; bot edits never retrigger the job. The job uses the inherited user secrets `RENOVATE_TOKEN` (the bot's PAT) and `RENOVATE_GITHUB_COM_TOKEN` (public GitHub lookups), and the bot needs write access to the repository.

## Provider distribution

`@wyattjoh/organism-alchemy` publishes TypeScript source for Bun consumers, including `src/runtime.ts`, which the Worker builder resolves relative to its own module. The package pins its Alchemy and Effect dependencies; consumers must keep their Effect overrides aligned.

It is released from GitHub to public npm; see [CI and releases](ci.md#releases). Only the provider is released; the private workspace and console are excluded. Never overwrite a published version.

## Agent skills

- [`skills/host-organism`](../skills/host-organism/SKILL.md) provides `/host-organism` (Codex: `$host-organism`), an opt-in workflow that sets up organismd as a service on a Linux server: host checks, bucket and credentials, install, and a verified API. It links to the published docs for commands and config, so keep the two in step.
- [`skills/setup-organism`](../skills/setup-organism/SKILL.md) provides `/setup-organism` (Codex: `$setup-organism`), an opt-in setup workflow that inventories an Alchemy project's Cloudflare dependencies, proposes compatible provider swaps, and configures the approved target without deploying or migrating data.
- [`skills/organismd`](../skills/organismd/SKILL.md) guides agents through deploying an App, including local provider integration, plan approval, verifying the App at its URL, and safe recovery. Its bundled references cover daemon prerequisites and optional features.

- [`skills/operate-organism`](../skills/operate-organism/SKILL.md) covers a running host: configuration, tokens, App data, the sandbox, storage credentials, sealed State, Tailscale and public hostnames.

Keep `docs/` and the website's pages short and written for people. Exact behavior, edge cases and internals belong in a skill's `references/`, or between `<!-- agents -->` markers on a website page ([how](../website/README.md)). The skills are installed without the repository, so link out of them with full URLs.

The website serves the same files: `bunx skills add https://organismd.dev` installs them once it is deployed. [`website/`](../website/README.md) holds its source, and `.github/workflows/website.yml` deploys it.

Install or load these directories using your agent harness's skill support; setup uses the companion `organismd` skill for provider constraints.
