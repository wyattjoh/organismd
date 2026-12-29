# Deployment prerequisites

## Consume the private provider

The provider `@wyattjoh/organism-alchemy` is published to the private Forgejo npm registry, from `packages/alchemy` in the organismd repository. For a new application, start from the create-organism-app template (`ssh://forgejo@git.trex-neon.ts.net/wyattjoh/create-organism-app.git`): its CLI, `create-organism-app create --agent`, renders a Bun + Effect app that already installs the provider, pins the versions below and carries a guarded Forgejo deploy. The rest of this section adapts an existing application repository.

Map the scope to the registry in the application's `.npmrc`, with nothing else in it:

```ini
@wyattjoh:registry=https://git.trex-neon.ts.net/api/packages/wyattjoh/npm/
```

The package-read credential belongs in the user's own untracked `~/.npmrc` (`//git.trex-neon.ts.net/api/packages/wyattjoh/npm/:_authToken=<token>`, mode 0600), never in the repository; a project `_authToken` line would override it. Reuse a saved credential, and ask the user before writing one.

Install the provider alone. Its manifest pins the Alchemy, `@alchemy.run/cloudflare` and Effect versions it was built with, so they come along:

```sh
bun add @wyattjoh/organism-alchemy
```

An application that already depends on any of them must resolve to the same versions: read the installed provider's `package.json`, match its pins, and hold every `@effect/*` package at that Effect version through `overrides`. Check with `bun why effect` that there is one copy; separate Effect copies can make Redacted secrets unreadable. Import `Cloudflare` from `@alchemy.run/cloudflare`, not from `alchemy/Cloudflare`, which provider releases up to 0.8.0 used. Commit the generated lockfile with its registry tarball and integrity.

Adapt the existing package manager and lockfile rather than adding a second one. Confirm the application can import `alchemy`, `@alchemy.run/cloudflare` (on the newer releases), `effect/Effect`, and `@wyattjoh/organism-alchemy`, and run its typecheck before deploying.

For a throwaway example inside the organismd checkout, install with `bun install --cwd packages --frozen-lockfile`, put the stack and Worker in `packages/alchemy`, and replace the package import with `./src/index.ts`. Run Alchemy from that directory. Keep such examples out of repository commits unless requested.

## Connect to an existing Organism

On a workstation, connect through an Alchemy profile: once the stack uses `Organism.providers()`, the user runs `bunx --bun alchemy profile edit --add Organism` beside `alchemy.run.ts` and enters the API URL and token at its prompts. A complete `ORGANISM_URL` and `ORGANISM_API_TOKEN` pair overrides the profile, and CI needs that pair. Deploying never needs the daemon's bucket credentials. For CI, the token is a deploy API token for that one stack and its stages, which the operator mints with `organismctl token create --name <repo>-ci --stack <Stack> --stage prod` (add `--allow create` for a first deploy or preview stages that create Apps, and `--allow delete` for a destroy); it reaches nothing of any other stack (ADR 0016). Supply these through the user's environment or secret manager. `ORGANISM_URL` is the API base URL, without `/status` or another route suffix. It is not an App's URL.

A live Organism deployment does not need Cloudflare credentials. `alchemy dev` is different: it runs Alchemy's stock local workerd provider and Alchemy's local state store, not organismd, so it needs no Organism credentials or profile. It still needs placeholder `CLOUDFLARE_ACCOUNT_ID` (32 hex digits) and `CLOUDFLARE_API_TOKEN`, or a Cloudflare profile. Local-dev success is not deployment verification.

## Start organismd only when needed

The daemon uses Linux-only process APIs; use a Linux host for it. By default it runs every Instance in a Landlock sandbox and refuses to start without Landlock ABI 9 (Linux 7.1 or newer); on an older kernel the operator must set `"sandbox": { "mode": "none" }`, which runs Instances unconfined. Confirm that choice with the user rather than making it for them. A deployment client can run elsewhere. In the organismd checkout, the `devenv shell` supplies the pinned Rust tools and the unmodified workerd binary. `src/workerd-version` holds the pinned version; organismd checks the executable against it at startup, so the config has no version key (`celld.*` keys are refused).

Provision an existing bucket with read, write, list, delete, and conditional-write permissions. Safe destructive cleanup requires strongly consistent, lexically ordered LIST results after writes and deletes. AWS S3 general-purpose buckets satisfy this; the devenv SeaweedFS service is for tests (SeaweedFS replaces MinIO in tests, CI and devenv). An arbitrary S3-compatible endpoint is not automatically suitable.

A minimal `organism.jsonc`:

```jsonc
{
  "bucket": "my-organism-bucket",
  "region": "us-east-1",
  "api": { "listen": "127.0.0.1:8081" },
  "budget": { "memoryMb": 4096 },
  "secrets": { "identityFile": "/run/secrets/organism-identity" },
  "storageCredentials": { "mode": "prefix", "backend": "aws" },
}
```

A fresh install must set `storageCredentials`: with it unset and no App yet, organismd refuses to start, naming the choices (`prefix` with `minio`, `aws` or `seaweedfs`; `bucketPerApp` with `r2`; or `shared`, where every App's Instances hold organismd's own credentials). `prefix` needs the `secrets` section, whose 0600 age identity encrypts each App's key, and an admin identity allowed to issue keys (`docs/operating.md`, "Scope storage credentials").

Choose the bucket, addresses and budget for the target. Set `endpoint` for an S3-compatible store. Keep AWS credentials (`AWS_ACCESS_KEY_ID`, `AWS_SECRET_ACCESS_KEY`, and optional `AWS_SESSION_TOKEN`) and the optional break-glass admin token `ORGANISM_API_TOKEN` in the daemon's environment, never in this file; day-to-day clients use API tokens minted with `organismctl token create`.

Instances take their loopback ports from `portRange` (default `{ "first": 20000, "last": 29999 }`). Keep it below the host's ephemeral range (`net.ipv4.ip_local_port_range`; the sandbox refuses an overlap), clear of `api.listen`, and large enough for one block of four ports per App. Under the sandbox no Worker can connect to a port in the range, or to the TCP API's port, on any host, so keep it narrow and clear of ports Workers fetch from.

Start from the checkout inside `devenv shell`:

```sh
cargo run -- daemon --config organism.jsonc
```

This is a long-running process: use a managed/background session, and bound the readiness check. Check `GET /status` on the authenticated TCP listener before continuing. A Unix socket is enabled independently for local `organismctl` commands; `api.listen` is what makes remote Alchemy deployments possible.

The TCP API serves plain HTTP. Keep it on a trusted network or protect it with an appropriate TLS front end; bearer authentication is not transport encryption. Without Tailscale or a `public` section, each App answers only on its Instance's loopback port; DNS, public HTTPS, and an ingress that follows the port after each Roll are the operator's to provide.

The config's `sandbox` section also takes `readPaths` (more paths every Instance may read, for a host whose workerd needs one) and `apiApps` (the Apps whose Workers may connect to the TCP API, such as the console). When a Worker fails on a denied path or port, read the denial with `journalctl -k` on the daemon host.

## Public hostnames

A Worker can be served on the public internet (its `domain`) only when the daemon config has a `public` section (`domains`, `tunnelTokenFile`, `pingap.listen`). organismd then runs `cloudflared` and Pingap itself, but the operator sets up the rest once: `pingap` 0.15 or newer and `cloudflared` 2025.4.0 or newer on `PATH`; a remotely-managed Cloudflare Tunnel whose ingress sends `*.<domain>` to `http://<pingap.listen>` with a final `http_status:404` catch-all; a proxied wildcard DNS record per domain; and the tunnel token in a file of organismd's user with mode 0600. The checkout's `docs/networking.md` section "Serve Apps publicly" is authoritative. Confirm these with the user before relying on a public URL; deploying a Worker with `domain` to an Organism without the section is refused.

## Source pointers

When working in the organismd checkout, consult:

- `docs/operating.md`: operator setup. `docs/deploying.md`: the canonical deployment example.
- `CONTEXT.md`: App, member, anchor Worker, Prefix, Artifact, Commit, and lease vocabulary.
- `packages/alchemy/src/component.ts`, `settings.ts`, `url.ts`, `providers.ts`, and `state.ts`: how Workers group into Apps and Commit, `organism` settings, URLs, provider mode, and Stack lease behavior.
- `docs/adr/0002-one-app-one-fleet-one-prefix.md`, `0007-destroy-deletes-prefix.md`, `0011-landlock-node-sandbox-and-public-endpoint.md`, and `0013-worker-is-the-deploy-unit.md`: isolation, data lifecycle, the Instance sandbox and public endpoint, and the deployment boundary.

One App owns one Cluster (a one-Instance Cluster at the App's Prefix). A resource with the same name bound by two Apps holds independent datasets; in `shared` storage-credentials mode all Apps share the bucket's credentials, so that is not an IAM security boundary; `prefix` mode gives each App its own key.

For a Tailscale-enabled Organism, the tailnet policy, OAuth client and `tailscale` config section are prerequisites too; see [Tailscale Services](tailscale.md).
