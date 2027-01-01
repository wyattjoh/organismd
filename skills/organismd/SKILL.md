---
name: organismd
description: Explains how to deploy applications to organismd through Alchemy. Use when deploying a Worker to an Organism or adapting an existing Alchemy stack to organismd.
---

# Deploy an App to organismd

## Goal

Deploy the application's Workers through Alchemy to the intended Organism and stage, preserving each App's existing Prefix on updates. Verify the application at its URL, not merely the deployment command's exit code.

## Completion criteria

- The user has confirmed the target Organism, stack, stage, and any data-destructive changes.
- The stack uses `Organism.providers()` and `Organism.state()` with stock `Cloudflare.Worker` and `Cloudflare.Website.*` resources, and no `Organism.App` (removed); the plan has no unexplained deletions or Replacements.
- Deployment succeeds, the App reports a non-null Version and a healthy Instance, and a request to the Worker's `url` (its public hostname, its Tailscale Service, or its Instance's port) returns the application's expected response.
- Report the physical App name, stage, Version, tested URL, and any remaining failures. If only guidance was requested, provide the concrete plan and commands without deploying.

## Boundaries

- Explore the application's existing stack, dependencies, entry point, bindings, and deployment configuration before proposing changes. Present the recommended integration and obtain confirmation before writing or deploying.
- Alchemy is the supported deployment path. `organismctl` provides status and D1, KV, and R2 Operator commands, not a deploy command; leave Artifact staging and Commit to the provider.
- Keep credentials in the user's environment or secret manager. Check their presence without printing values; never embed them in config or source.
- Preserve stack name, explicit stage, resource logical IDs, and state backend for updates. Destroying an App's last Worker deletes the App's Prefix and data, and a deployed Worker never moves to another App. Obtain specific approval before either operation. Never destroy as a recovery shortcut.
- `Organism.state()` owns deployment state and the Stack lease in live deploys. Preserve both; do not bypass a lease conflict by switching to local state or deleting state. `alchemy dev` uses Alchemy's local state instead, with no lease.

## Establish the target

Read [prerequisites](references/prerequisites.md) when installing the provider package, preparing an application repository, or starting organismd. Reuse a running daemon. To set one up as a service on a server, tell the user to run `/host-organism` (Codex: `$host-organism`).

Identify:

- **API URL**: `ORGANISM_URL`, pointing to organismd's authenticated TCP API, with `ORGANISM_API_TOKEN` supplied separately: in CI a deploy API token scoped to the stack and its stages (`organismctl token create --stack <Stack> --stage <stage>`, minted by the operator), which gets 403 for any other stack's Apps or State. Read `GET /status` before planning to confirm the Organism's id and existing Apps.
- **How clients reach a Worker**: with Tailscale, its own Service at `https://<script>.<tailnet>.ts.net` unless its `workersDev` is `false`; without it, only its App's Instance's loopback port, which an operator's own ingress fronts; and, when it sets `domain` on an Organism whose `GET /status` reports `public.enabled`, `https://<domain>` through Cloudflare. The Worker's `url` output picks the first of public hostname, Service URL and loopback. The API address is not an application URL.
- **Sandbox**: `GET /status` reports `sandbox.mode`. Under `landlock`, the default, a Worker can't connect to the daemon's `portRange`, TCP API or `public.pingap.listen` ports on any host, and only Apps in the daemon's `sandbox.apiApps` reach the API. Worker outbound otherwise reaches public, private and local hosts over TLS; containers are not supported. Changing the sandbox is the operator's decision, not a deploy step.
- **Stack and stage**: use an explicit `--stage` on every command; a changed stage creates separate state and Apps.
- **Workers and resources**: the Worker is the deploy unit. Workers joined by service bindings, either way, are one App, sharing one Instance, Prefix and dataset, named after its primary Worker (the one no other binds, else the one of those whose logical ID sorts first). KV, D1, R2, Queues, Durable Objects, crons, static assets, and Vite (TanStack Start, React Router, Foldkit, SPA), Astro and StaticSite Websites are supported within workerd's limits. A stack cannot mix real Cloudflare providers with Organism providers for the same resource types.

For secret values, assets, or unsupported Cloudflare features, read [feature constraints](references/features.md) before adapting the stack. When `GET /status` reports `tailscale.enabled`, or the user wants a Worker on a tailnet, read [Tailscale Services](references/tailscale.md) for the service URL, its states, and the operator's policy and OAuth client prerequisites.

## Define the stack

Reuse stock `Cloudflare.Worker` and `Cloudflare.Website.*` resources and binding layers. Swap only the providers and state; the stack yields its Workers and returns their `url`, as on Cloudflare. In an application repository with the provider installed:

```ts
// alchemy.run.ts
import * as Alchemy from "alchemy";
import * as Cloudflare from "@alchemy.run/cloudflare";
import * as Effect from "effect/Effect";
import * as Organism from "@wyattjoh/organism-alchemy";

export default Alchemy.Stack(
  "Hello",
  { providers: Organism.providers(), state: Organism.state() },
  Effect.gen(function* () {
    const worker = yield* Cloudflare.Worker("Api", {
      main: "./worker.ts",
      compatibility: { date: "2026-09-01" },
      // Optional; organism-only, ignored by Cloudflare's providers.
      organism: { memoryMb: 256 },
    });
    const { app, version, port } = Organism.attributesOf(worker);
    return { url: worker.url, app, version, port };
  }),
);
```

```ts
// worker.ts
export default {
  fetch() {
    return new Response("Hello from organismd");
  },
};
```

Adapt the example's IDs and compatibility date to the application. Declare only Workers and Websites: a Worker's service bindings (`bindWorker`, `Fetch`, or a Worker in `env`) put the Workers they join in its App, and the App's primary Worker Commits them all at once.

- **`organism` settings.** The optional `organism` key on a Worker's or Website's props holds App-wide `memoryMb`, `recordRequests` (`false` stops [request counting](https://organismd.dev/docs/observability.md#request-metrics), which costs CPU, throughput and memory; an organismd too old for it refuses the deploy), `storageWarnAtMb` (status and the console warn above this many MB of storage; nothing is blocked; a deploy without it removes it, also one set with `organismctl`; an organismd too old for it refuses the deploy, and one older than the setting neither runs nor lists an App with it, so remove it before a downgrade), `protect` (`true` refuses to delete the App, `alchemy destroy` included; the provider turns it on after the first Commit succeeds and a deploy without it turns it off, also one set with `organismctl`; to destroy, deploy without it or run `organismctl app update APP --protect off`; an organismd too old for it refuses the deploy, and one older than the setting neither runs nor lists a protected App, so turn it off before a downgrade), `nodeEnv` (the App's `env`: compatibility metadata on workerd, not Worker bindings or process environment), and `outbound` (the tailnet destinations the App may call, see the Tailscale reference), which any Worker of the App may set but two may not set differently, the App-wide `tailscale.appTags` (the tags of the App's own machine, on an Organism with App machines), and the Worker's own `tailscale.tags`. Every App runs exactly one Instance; `memoryMb` overrides its share of the daemon's budget; `placementWeight` is retired and refused.
- **Names.** Leave `name` unset unless a pinned script name is intentional; the default physical name includes Alchemy's instance ID, and the primary Worker's names the App and its Prefix. A deployed App keeps its name as Workers join it. A deployed Worker's pinned `name` can't change: the plan refuses it, since its Durable Object data is keyed by the script name. That includes adding a first `name` to a Worker deployed under its generated one, unless the pin is exactly that name, so choose a custom name before the first deploy. Keep the name, or remove the Worker (which deletes its data) and deploy it again under the new name.
- **URLs.** `workersDev` (on by default) gives a Worker its own Service; `workersDev: false` keeps it private, reachable only through service bindings. `domain: "shop.example.com"` (or `{ name, aliases }`) gives it public hostnames, each exactly one label under one of the Organism's `public.domains`; organismd refuses them without that section or when another App holds one. The public URL serves only once the operator's tunnel and wildcard DNS exist (see [prerequisites](references/prerequisites.md#public-hostnames)). `Cloudflare.Worker.URL` in `env` resolves before the build to the Worker's own URL (`VITE_PUBLIC_URL: Cloudflare.Worker.URL` inlines it into a Vite client), and is refused for a Worker with neither a Service nor a `domain`.
- **Attributes.** `worker.url` is `https://<domain>`, else the Service URL, else `http://127.0.0.1:<port>`, which configures no DNS or TLS; `worker.urls` lists them all. `Organism.attributesOf(worker)` gives the App's name, whether the Worker is its primary Worker, the App's Version, its Instance's port, the Worker's Service and public hostnames. URL and port are as of the last deploy; `GET /apps/{name}` reports the Instance's current `port`.
- **Migrating an `Organism.App` stack.** Remove the App, pin its old Primary Worker's `name` to the App's name, move its settings onto the Worker (`organism`, `domain`, `workersDev`), and deploy with `--adopt`, which takes the App over and keeps its Prefix and data. Without `--adopt` the plan fails, naming the App. Read [migrating from `Organism.App`](references/migrating-organism-app.md) first: it maps each prop.
- **More detail.** Read [deployment details](references/deploy-details.md) for non-interactive profile setup, deploying the console, URL resolution, Website kinds, and known limitations.

## Plan, approve, deploy, verify

Run from the application directory containing `alchemy.run.ts`, with the API URL and token already supplied. Use the project's existing Alchemy command when present; the pinned package's direct entry point is:

```sh
bun node_modules/alchemy/bin/cli.js plan --stage dev
# After the user approves the plan:
bun node_modules/alchemy/bin/cli.js deploy --stage dev --yes
```

Replace `dev` with the confirmed stage. `plan` needs access to organismd and takes a Stack lease; it builds/checks the Worker but does not deploy the App. Resolve provider refusals before applying; some output-dependent constraints can only be checked during deployment. `--yes` enables a non-interactive apply, not permission to skip user approval.

Inspect the remote target and test the App, substituting its URL and application health path:

```sh
curl --fail-with-body --max-time 15 \
  -H "Authorization: Bearer $ORGANISM_API_TOKEN" "$ORGANISM_URL/status"
curl --fail-with-body --max-time 15 "$APP_URL/"
```

`APP_URL` is the stack's `url` output (test every entry of `urls` for a Worker with a `domain`); without Tailscale, run the request on the daemon host, or through the operator's ingress, using the App's current `port`. Match the App by its returned physical name; confirm its Version and its Instance's `running`, `ready` and `health` fields. Verify an application-specific response or behavior, not just HTTP 200. On the daemon host, `organismctl status --json`, and `organismctl app show APP_NAME` use the local Unix socket; read logs with `GET /apps/APP_NAME/logs`; in a source checkout use `cargo run --` in place of `organismctl`.

Give deploy/diagnostic commands an explicit execution timeout and bound any readiness wait. If a timeout expires, inspect status and report what is live before retrying: a lost response does not prove that Commit failed.

## Recovery and updates

- **Missing configuration, unreachable API, or 401:** check `api.listen`, API URL, connectivity, and matching token. A working Unix socket does not prove the TCP API is configured.
- **Stack lease conflict:** identify the reported holder and let it finish; after a crashed deployment, wait for its lease to expire (default 60 seconds, configurable in `Organism.state()`). After lease loss, restore connectivity and inspect the live App before retrying.
- **Interrupted deploy:** retry the same stack and stage after inspection. The provider recovers an App only when its owner matches the primary Worker's resource instance. For a pinned-name conflict with a different owner, choose another name or leave it unset, unless the user confirms this deploy is taking that App over (`--adopt`, as when migrating from `Organism.App`); do not delete the other App.
- **Plan refuses moving a Worker between Apps:** a binding added or removed would join two deployed Apps or split one. Its data stays in its App's Prefix, so keep the binding topology, or confirm with the user a separate deploy plan; never destroy to get around it.
- **API looks healthy but HTTP fails:** verify the App's URL (its Service state, or its current `port` and the operator's ingress), then Instance health and App logs. Starting a second daemon against the same bucket is refused by the Bucket lease.
- **A Worker's outbound fetch or file access fails only on the Organism:** suspect the sandbox. Check the target port against `portRange` and the API port, and ask the operator to read `journalctl -k` on the daemon host for Landlock denials.
- **Ordinary code/config update:** repeat plan, approval, deploy, and verification with the same identities. Use `Alchemy.renamedFrom` for an intentional logical-ID rename that must preserve the Worker; review the resulting plan.
- **Approved destruction:** use the same stack and stage's Alchemy `destroy --stage STAGE --yes`. A failed DELETE may already be irreversible: inspect `deleting`, `cleanupError`, and cleanup retry diagnostics. organismd retries durable tombstones automatically. Report completion only after the App is absent, not after a cleanup error.
