# organismctl

Run several [celld](https://github.com/denoland/celld) applications side by side on one host. organismctl supervises their processes, divides the host's resources between them, and routes incoming HTTP requests by hostname. Deploy Workers through [Alchemy](https://alchemy.run/) without managing a separate celld Fleet, bucket layout, or listener for each application.

This repository contains **organismd** (the daemon), **organismctl** (its command-line client), and a local Alchemy provider package in [`packages/alchemy`](packages/alchemy). The provider package is private and is not published.

## How it works

An **App** owns one celld **Fleet**, one **Prefix** in a shared bucket, and one or more **Nodes** (celld processes). The shared **Ingress** routes requests to an App by its **Host**. An App's KV, D1, Queue, R2, and Durable Object data stay under its Prefix; binding the same named resource from two Apps does not share their data. All Apps use the same bucket credentials, so this is not a per-App IAM boundary.

Alchemy builds a Worker into an **Artifact** and stages it with organismd. An App **Commits** that Artifact by running the pinned, unmodified `celld deploy` against its Prefix. organismd keeps the App **Registry**, staged Artifacts, Alchemy state, and optional Brokered secrets in the same bucket under `_organism/`. A **Bucket lease** prevents two daemons from owning that bucket at once; a **Stack lease** prevents concurrent Alchemy deployments of one stack and stage from interleaving their state changes. A replacement host can restore the Organism from the bucket.

The provider supports Workers, Durable Objects, KV, D1, R2, Queues, Cron Triggers, static assets, and registry-backed containers (experimental). An App serves one Primary Worker; Co-hosted Workers and service bindings are not supported. For the domain terms and design trade-offs, see [CONTEXT.md](CONTEXT.md) and the [architecture decisions](docs/adr/).

## Run an Organism

Use the repository's [devenv](https://devenv.sh/) shell for the pinned Rust toolchain and celld binary. You need an existing S3 bucket and credentials with permission to read, write, list, and delete objects and to perform conditional writes. Destructive App cleanup also requires strongly consistent LIST and HEAD results after writes and deletes: an empty LIST is how organismd confirms a Prefix is gone, and HEAD confirms each batch makes deletion progress. LIST key ordering is not required. AWS S3 general-purpose buckets and the local MinIO test service provide this; eventually consistent LIST backends cannot safely confirm cleanup. For an S3-compatible store, set `endpoint` and `region` as appropriate; without `endpoint`, organismd uses AWS S3.

Create `organism.jsonc` (choose your own bucket and addresses):

```jsonc
{
  "bucket": "my-organism-bucket",
  "region": "us-east-1",
  "ingress": { "listen": "127.0.0.1:8080" },
  "api": { "listen": "127.0.0.1:8081" },
  "celld": { "version": "0.6.0" },
  "budget": { "memoryMb": 4096, "placementWeight": 8 },
}
```

`ingress.listen` serves plain HTTP. `api.listen` enables the TCP API that Alchemy uses; every TCP request needs the bearer token from `ORGANISM_API_TOKEN`. The local `organismctl` client uses the API's Unix socket instead (by default under `$XDG_RUNTIME_DIR/organism/`, or under the user's state directory). Keep the token and bucket credentials in the environment, not the config file.

```sh
devenv shell
export AWS_ACCESS_KEY_ID=... AWS_SECRET_ACCESS_KEY=... ORGANISM_API_TOKEN=...
cargo run -- daemon --config organism.jsonc
```

In another devenv shell, inspect the running Organism:

```sh
cargo run -- status --json
# After deploying an App, use its name from status to inspect its Fleet:
cargo run -- celld APP_NAME -- diagnose
```

The daemon's configuration is global; Alchemy supplies each App's Hosts and Node count. `secrets.listen` and `ORGANISM_SECRETS_IDENTITY` are required only if you use Brokered secrets. Container Apps additionally need a reachable rootful Docker or Podman engine and registry-pullable images. See [AGENTS.md](AGENTS.md) for development-specific behavior and constraints.

## Deploy an App

Stacks use stock `Cloudflare.Worker` resources with `Organism.providers()` and pair the Worker with an `Organism.App`. `Organism.state()` keeps the stack's state in the Organism's bucket. This example assumes `alchemy.run.ts` and `worker.ts` are in `packages/alchemy/`, where the local provider and Alchemy dependencies are available (change the import path if you integrate the package into another project):

```ts
// alchemy.run.ts
import * as Alchemy from "alchemy";
import * as Cloudflare from "alchemy/Cloudflare";
import * as Effect from "effect/Effect";
import * as Organism from "./src/index.ts";

export default Alchemy.Stack(
  "Hello",
  { providers: Organism.providers(), state: Organism.state() },
  Effect.gen(function* () {
    const worker = yield* Cloudflare.Worker("Api", {
      main: "./worker.ts",
      compatibility: { date: "2026-09-01" },
    });
    const app = yield* Organism.App("Hello", {
      worker,
      hosts: ["hello.example"],
    });
    return { url: app.url };
  }),
);
```

```ts
// worker.ts
export default {
  fetch() {
    return new Response("Hello from organismctl");
  },
};
```

With organismd running and its TCP API reachable, install the local package's dependencies and deploy the stack:

```sh
bun install --cwd packages --frozen-lockfile
cd packages/alchemy
export ORGANISM_URL=http://127.0.0.1:8081 ORGANISM_API_TOKEN=...
bun ../node_modules/alchemy/bin/cli.js deploy --stage dev --yes
curl -H 'Host: hello.example' http://127.0.0.1:8080/
```

Point `hello.example` at Ingress (or send its Host header as above). Destroy the stack with `bun ../node_modules/alchemy/bin/cli.js destroy --stage dev --yes`; destroying an App removes its Prefix and its data. The provider is not a Cloudflare API emulator: unsupported celld bindings and features are refused, often at plan time. See [the provider package](packages/alchemy) and [ADR 0003](docs/adr/0003-alchemy-provider-swap.md) for the integration boundary.

## Agent skill

[`skills/organismd`](skills/organismd/SKILL.md) guides agents through deploying an App, including local provider integration, plan approval, Ingress verification, and safe recovery. Its bundled references cover daemon prerequisites and optional features. Install or load that directory using your agent harness's skill support.

## Develop

```sh
devenv shell
bun install --cwd packages --frozen-lockfile
lefthook install           # enable repository-owned pre-commit checks
cargo build
cargo test                 # integration tests need devenv's MinIO service
bun run --cwd packages/alchemy format:check
bun run --cwd packages/alchemy lint
bun run --cwd packages/alchemy typecheck
bun run --cwd packages/alchemy test
```

Run `devenv test` to start MinIO and run Rust formatting, Clippy, Oxfmt, Oxlint, type checking, and all tests, including real Alchemy stack tests. Lefthook checks staged Rust and Alchemy files before commits; Clippy runs on Linux only because the daemon currently uses Linux-only process APIs and cannot compile on macOS. `git commit --no-verify` bypasses hooks in an emergency, and `lefthook uninstall` removes the installed shims without removing the configuration. Alternatively, run `devenv up` in one terminal and `cargo test` inside `devenv shell` in another. MinIO is for local testing and is not a celld-qualified storage backend. Read [AGENTS.md](AGENTS.md) and the relevant [path-scoped rules](.claude/rules/) before changing code.
