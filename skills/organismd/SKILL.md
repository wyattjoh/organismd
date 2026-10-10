---
name: organismd
description: Explains how to deploy applications to organismd through Alchemy. Use when deploying a Worker to an Organism or adapting an existing Alchemy stack to organismd.
---

# Deploy an App to organismd

## Goal

Deploy the application's Primary Worker through Alchemy to the intended Organism and stage, preserving its existing Prefix on updates. Verify the application at its URL, not merely the deployment command's exit code.

## Completion criteria

- The user has confirmed the target Organism, stack, stage, and any data-destructive changes.
- The stack uses `Organism.providers()`, `Organism.state()`, and an `Organism.App` referencing its Worker; the plan has no unexplained deletions or Replacements.
- Deployment succeeds, the App reports a non-null Version and a healthy Node, and a request to the App's URL (its Tailscale Service, or its Node's port) returns the application's expected response; for an App with `public`, its public URL does too.
- Report the physical App name, stage, Version, tested URL, and any remaining failures. If only guidance was requested, provide the concrete plan and commands without deploying.

## Boundaries

- Explore the application's existing stack, dependencies, entry point, bindings, and deployment configuration before proposing changes. Present the recommended integration and obtain confirmation before writing or deploying.
- Alchemy is the supported deployment path. `organismctl` provides status and celld operator commands, not a deploy command; leave Artifact staging and Commit to the provider.
- Keep credentials in the user's environment or secret manager. Check their presence without printing values; never embed them in config or source.
- Preserve stack name, explicit stage, resource logical IDs, and state backend for updates. An App Replacement gets a fresh, empty Prefix; destroying an App deletes its Prefix and data. Obtain specific approval before either operation. Never destroy as a recovery shortcut.
- `Organism.state()` owns deployment state and the Stack lease in live deploys. Preserve both; do not bypass a lease conflict by switching to local state or deleting state. `alchemy dev` uses Alchemy's local state instead, with no lease.

## Establish the target

Read [prerequisites](references/prerequisites.md) when locating the private provider package, preparing an application repository, or starting organismd. Reuse a running daemon unless host setup is requested.

Identify:

- **API URL**: `ORGANISM_URL`, pointing to organismd's authenticated TCP API, with `ORGANISM_API_TOKEN` supplied separately. Read `GET /status` before planning to confirm the Organism's id and existing Apps.
- **How clients reach the App**: with Tailscale, its Service at `https://<app>.<tailnet>.ts.net`; without it, only its Node's loopback port, which an operator's own ingress fronts; and, when the App sets `public` on an Organism whose `GET /status` reports `public.enabled`, `https://<public hostname>` through Cloudflare. The API address is not an application URL.
- **Sandbox**: `GET /status` reports `sandbox.mode`. Under `landlock`, the default, a Worker can't connect to the daemon's `celld.portRange` or TCP API ports on any host, only Apps in the daemon's `sandbox.apiApps` reach the API, and container Commits are refused. Changing the sandbox is the operator's decision, not a deploy step.
- **Stack and stage**: use an explicit `--stage` on every command; a changed stage creates separate state and Apps.
- **Worker and resources**: one App serves one Primary Worker. KV, D1, R2, Queues, Durable Objects, crons, and static assets are supported within celld's limits. Workers the Primary Worker binds through service bindings deploy into the same App as its Co-hosted Workers. `workerServices` gives any of the App's Workers a Service name of its own, which a generated router sends requests for to it. A stack cannot mix real Cloudflare providers with Organism providers for the same resource types.

For secret values, assets, containers, or unsupported Cloudflare features, read [feature constraints](references/features.md) before adapting the stack. When `GET /status` reports `tailscale.enabled`, or the user wants the App on a tailnet, read [Tailscale Services](references/tailscale.md) for the service URL, its states, and the operator's policy and OAuth client prerequisites.

## Define the stack

Reuse stock `Cloudflare.Worker` resources and binding layers. Swap the providers, use bucket-backed state, and pair each Primary Worker with an App. In an application repository with the local package installed:

```ts
// alchemy.run.ts
import * as Alchemy from "alchemy";
import * as Cloudflare from "alchemy/Cloudflare";
import * as Effect from "effect/Effect";
import * as Organism from "@wyattjoh/organism-alchemy";

export default Alchemy.Stack(
  "Hello",
  { providers: Organism.providers(), state: Organism.state() },
  Effect.gen(function* () {
    const worker = yield* Cloudflare.Worker("Api", {
      main: "./worker.ts",
      compatibility: { date: "2026-09-01" },
    });
    const app = yield* Organism.App("Hello", { worker });
    return { name: app.name, url: app.url, port: app.port, version: app.version };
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

Adapt the example's IDs and compatibility date to the application. Pair an App with each Worker clients reach directly, not with the Workers it binds: `Organism.App` finds those from the Primary Worker's service bindings, so declare it after its Workers, and give one a name of its own through `workerServices` when clients reach it directly too. Every App runs exactly one Node; `memoryMb` and `placementWeight` override its share of the daemon's budget. Leave `App.name` unset unless a pinned Prefix is intentional; the default physical name includes Alchemy's instance ID. `App.env` is Node process configuration, not Worker bindings. Read real application URLs from the App, not the Worker's synthetic Cloudflare attributes. On a Tailscale-enabled Organism `app.url` is the App's `https://` Tailscale Service URL; otherwise it is `http://127.0.0.1:<port>`, which configures no DNS or TLS. `app.url` and `app.port` are as of the last deploy; `GET /apps/{name}` reports the Node's current `port`. On an Organism whose config has a `public` section, `public: { hostname }` asks for a public hostname, exactly one label under one of its `public.domains` (`public: {}` asks for `<app>.<first domain>`); organismd refuses it on an Organism without that section or when another App holds the hostname, and the App reports it as `publicHostname` and `publicUrl`. The public URL serves only once the operator's tunnel and wildcard DNS exist (see [prerequisites](references/prerequisites.md#public-hostnames)).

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

`APP_URL` is the stack's `url` output (test `publicUrl` as well for a public App); without Tailscale, run the request on the daemon host, or through the operator's ingress, using the App's current `port`. Match the App by its returned physical name; confirm its Version and its Node's `running` and `healthy` flags. Verify an application-specific response or behavior, not just HTTP 200. On the daemon host, `organismctl status --json` and `organismctl celld APP_NAME -- diagnose` use the local Unix socket; in a source checkout use `cargo run --` in place of `organismctl`.

Give deploy/diagnostic commands an explicit execution timeout and bound any readiness wait. If a timeout expires, inspect status and report what is live before retrying: a lost response does not prove that Commit failed.

## Recovery and updates

- **Missing configuration, unreachable API, or 401:** check `api.listen`, API URL, connectivity, and matching token. A working Unix socket does not prove the TCP API is configured.
- **Stack lease conflict:** identify the reported holder and let it finish; after a crashed deployment, wait for its lease to expire (default 60 seconds, configurable in `Organism.state()`). After lease loss, restore connectivity and inspect the live App before retrying.
- **Interrupted deploy:** retry the same stack and stage after inspection. The provider recovers an App only when its owner matches that resource instance. For a pinned-name conflict with a different owner, choose another name or leave it unset; do not delete the other App.
- **API looks healthy but HTTP fails:** verify the App's URL (its Service state, or its current `port` and the operator's ingress), then Node health and celld diagnostics. Starting a second daemon against the same bucket is refused by the Bucket lease.
- **A Worker's outbound fetch or file access fails only on the Organism:** suspect the sandbox. Check the target port against `celld.portRange` and the API port, and ask the operator to read `journalctl -k` on the daemon host for Landlock denials.
- **Ordinary code/config update:** repeat plan, approval, deploy, and verification with the same identities. Use `Alchemy.renamedFrom` for an intentional logical-ID rename that must preserve the App; review the resulting plan.
- **Approved destruction:** use the same stack and stage's Alchemy `destroy --stage STAGE --yes`. A failed DELETE may already be irreversible: inspect `deleting`, `cleanupError`, and cleanup retry diagnostics. organismd retries durable tombstones automatically. Report completion only after the App is absent, not after a cleanup error.
