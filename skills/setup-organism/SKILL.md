---
name: setup-organism
description: Configure an Alchemy project for Organism, adapting compatible Cloudflare resources without deploying.
disable-model-invocation: true
---

# Set up an Alchemy project for Organism

## Goal

Configure the project's chosen Alchemy stack to target the intended Organism, preserving compatible Worker code and bindings. Leave a validated configuration and an explicit deployment handoff; setup does not deploy or migrate production data.

## Completion criteria

- Every Cloudflare resource, binding, Worker option, and deployment integration is classified as reusable, adaptable, or unsupported; the user has approved the changes and any retained Cloudflare dependencies.
- The project resolves `@wyattjoh/organism-alchemy` with its compatible Alchemy and Effect versions, and uses `Organism.providers()` and `Organism.state()` in place of Cloudflare's, with the stack's Workers and Websites otherwise unchanged (`Organism.App` no longer exists).
- The selected Organism, stack, explicit stage, credential source, and how clients reach each Worker (its `domain`, its Tailscale Service, or an operator's ingress in front of its App's Node's port) are confirmed. Application URLs come from the Worker's own `url`, as on Cloudflare.
- Formatting, lint, typecheck, and relevant tests pass where available. With credentials and a reachable API, the Alchemy plan passes with no unexplained deletions or Replacements. Otherwise report setup as partially verified, naming the missing prerequisite and exact validation command.
- Report changed files, compatibility gaps, data/cutover work still required, validation results, and the explicit-stage plan/deploy commands to use next. Distinguish configured from deployed.

## Boundaries

- Explore, present the recommended integration, obtain confirmation, then write. Setup approval covers local project changes and dependency installation, not deployment, destruction, data copying, DNS/URL cutover, registry publishing, or daemon/tailnet changes; each needs separate approval.
- Preserve existing Organism stack/stage identities, resource logical IDs, pinned Worker names, App names, state, and leases on updates. Destroying an App's last Worker deletes its Prefix and data, and a deployed Worker never moves to another App. Never destroy to fix setup or a name/lease conflict.
- A provider/state swap from Cloudflare is a new target, not an adoption or data migration. Preserve the original Cloudflare stack and state for rollback; propose a separate Organism stack entry for an already-deployed project. Obtain approval for the target/state separation and a data/cutover plan before changing its deployment path.
- Keep credentials in the environment, Alchemy profiles, or the project's secret manager; inspect presence without exposing values. Keep API tokens out of source, examples, logs, and command-line literals.
- Keep unsupported features intact until the user chooses an alternative or explicitly accepts their removal. If an essential feature has no compatible implementation, stop that conversion and explain the blocker rather than delivering a silently degraded application.

## Explore and propose

Read the target repository's guidance, manifests/lockfile, Alchemy stack entries, Worker/runtime entry points, binding layers, build scripts, and CI/deployment configuration. Identify the installed Alchemy API generation: this provider uses the Effect-based `Alchemy.Stack` API, not legacy async Alchemy. Treat a required Alchemy/Effect upgrade as a separate decision, not a mechanical import replacement.

Locate the organismd source checkout. If `$SKILL_DIR/../..` contains `packages/alchemy/package.json` and `docs/adr/0013-worker-is-the-deploy-unit.md`, use it; otherwise ask for its location. The provider is private, published to the Forgejo npm registry rather than npm. Read its manifest and `packages/package.json` overrides for authoritative versions, and `packages/alchemy/src/index.ts`, `packages/alchemy/src/providers.ts`, and `packages/alchemy/src/checks.ts` for the available API and refusals. Installed source wins over newer general Alchemy examples.

Call the Skill tool with "organismd" for provider prerequisites and feature constraints, keeping this task setup-only rather than following its deployment workflow. When general Alchemy syntax needs clarification, call the Skill tool with "alchemy" and check the answer against the project's pinned dependency. Where the harness has no Skill tool, use its supported skill-loading mechanism. If the companion skill is unavailable, use the checkout's README, relevant ADRs, and provider source rather than guessing.

Present an inventory with `component → proposed change → limitation/data impact`. The integration is a **provider swap**, not a rename to nonexistent `Organism.Worker`, `Organism.KV`, or `Organism.R2` exports:

| Existing component                                              | Recommended treatment                                                                                                                                                                                                                       |
| --------------------------------------------------------------- | ------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| `Cloudflare.providers()`                                        | Replace the provider layer with `Organism.providers()` for the Organism stack. One stack cannot combine real Cloudflare and Organism providers for the same resource types; isolate retained Cloudflare infrastructure in a separate stack. |
| `Cloudflare.Worker`, KV, D1, R2, Queues, Durable Objects, crons | Reuse stock resources and binding layers within provider limits; Workers joined by service bindings become one App. Data is independent per App's Prefix, even when resource declarations are shared. Existing Cloudflare data is not copied. |
| Worker routes/custom domains                                    | `domain` (with `aliases`) works when the Organism has a public endpoint and each hostname is one label under its `public.domains`; `workersDev` gives a Worker its own Tailscale Service. `routes`, `domain.redirects`, zone props and Access policy are refused. |
| Worker assets/framework helpers                                 | `Cloudflare.Website.Vite` (TanStack Start, React Router, Foldkit, SPA), `Astro` and `StaticSite` deploy unchanged, built by Alchemy; Astro needs `@alchemy.run/frontend-frameworks` at Alchemy's version and `astro` 7. Other Website kinds are refused. `assets.runWorkerFirst` can replace `serveDirectly` only after reviewing routing behavior. |
| Worker env/secrets                                              | Keep Worker `env` or stock bindings; strings are vars, structured values are JSON, and Effect `Redacted` values are Brokered secrets. `organism.nodeEnv` configures Node processes, not Worker bindings. |
| Containers                                                      | Experimental: retain stock `Cloudflare.Container` only with a supported hosted Durable Object and an already-built, host-pullable registry image. Local image builds and Cloudflare's registry are unsupported.                             |
| Other Cloudflare features                                       | Verify against provider source. Service bindings to Workers of the same stack put both Workers in one App; cross-Worker Durable Objects, Workflows, Python Workers, Access, and tail consumers have no supported automatic conversion.          |

Check queue consumer ownership, Durable Object class changes, cross-App data sharing, reserved `__ORGANISM_` env names, and single-module bundling before declaring compatibility. For secrets, confirm the existing Organism has its secret broker configured and runtime reads happen in handlers/methods, not module scope or synchronous Durable Object constructors.

Confirm unresolved decisions together, leading with recommendations: stack entry and stage, provider release, any coordinated version upgrade, credential source, API URL, Tailscale Service or operator ingress, and unsupported-feature/data handling. Distinguish the authenticated API address from a Worker's URL. Reuse an existing Organism; host provisioning is outside this skill.

## Configure the approved target

Use the existing package manager/workspace and lockfile. Install `@wyattjoh/organism-alchemy` from the Forgejo npm registry as the organismd skill's prerequisites describe: a project `.npmrc` holding only the scope-to-registry mapping, the read credential in the user's own `~/.npmrc`, and an exact release pinned with its Alchemy/Effect versions and required `@effect/*` overrides. Ensure the provider and application resolve a single Effect installation: separate copies can make Redacted secrets unreadable. Commit the generated lockfile; never link a machine-only `file:` path.

Reuse the existing resource declarations and compose the Organism provider with unrelated provider layers the stack still needs. Adapt this minimal example to the approved stack and existing Worker rather than replacing the whole stack:

```ts
import * as Alchemy from "alchemy";
import * as Cloudflare from "@alchemy.run/cloudflare";
import * as Effect from "effect/Effect";
import * as Organism from "@wyattjoh/organism-alchemy";

export default Alchemy.Stack(
  "Hello",
  { providers: Organism.providers(), state: Organism.state() },
  Effect.gen(function* () {
    const worker = yield* Cloudflare.Worker("Api", {
      main: "./src/worker.ts",
    });
    return { url: worker.url };
  }),
);
```

Preserve the Worker's existing compatibility settings, env, exports, and bindings. Leave a Worker's `name` unset unless a pinned script name is intentional (the App's anchor's names its Prefix). Organism-only settings go in the optional `organism` key on the Worker's props (`memoryMb`, `placementWeight`, `nodeEnv`, `tailscale.tags`), which Cloudflare's providers ignore. `worker.url` is its `domain` URL, else its Tailscale Service URL, else, for the App's anchor only, `http://127.0.0.1:<port>`; only `domain` uses the Organism's public endpoint, and nothing else provisions DNS or public TLS. To move a stack still on `Organism.App`, follow the organismd skill's migration (pin the old Primary Worker's `name`, move the settings onto it, deploy with `--adopt`) as a separately approved deploy.

Document either an Alchemy profile with the `Organism` auth provider or the complete `ORGANISM_URL`/`ORGANISM_API_TOKEN` environment pair. Profile setup becomes available after the stack registers `Organism.providers()`; let the user enter credentials through masked prompts. CI needs both environment variables; its token should be a deploy API token scoped to the stack and its stages, which the Organism's operator mints with `organismctl token create --stack <Stack> --stage <stage>` (with `--allow create` when the deploy creates its Apps). A complete environment pair overrides a profile; a partial pair does not combine with stored credentials.

Update approved scripts, env-name templates, stack outputs, and CI configuration for the selected entry/profile/stage. Retain Cloudflare credentials needed by separate stacks or `alchemy dev`: local dev uses stock workerd and Alchemy's local state, so it needs no Organism credentials, but still needs a Cloudflare profile or placeholder account ID/token. Local-dev success does not verify organismd compatibility.

## Validate and hand off

Run the project's formatter, lint/typecheck, and relevant tests, including asset builds required by the stack. Resolve all supported package imports and confirm one Effect installation. When credentials are available, check authenticated `GET /status` to confirm the Organism and its existing Apps, then run the project's Alchemy plan command with the confirmed entry, profile, and explicit `--stage`. Planning builds/checks the Worker and takes a Stack lease; it does not deploy the App. Bound commands and readiness checks with timeouts.

Resolve provider refusals without weakening capability checks. Some output-dependent checks only run during reconciliation, so a successful plan is not proof of runtime compatibility. If credentials, network access, or a lease block the plan, preserve the configured target, record the blocker, and provide the command to rerun; do not switch to local state or claim full verification.

Finish with the exact next commands using the project's installed CLI and confirmed stage. Leave deploy/destroy unexecuted. If the user requests deployment separately, call the Skill tool with "organismd" for plan approval, deployment, verification, and recovery.
