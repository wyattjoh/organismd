---
status: accepted
---

# Workflows, retired Durable Object classes, dotted names and Domain's backfill

An Alchemy stack built on `@alchemy.run/domain` declares, on every deploy, a Workflow (its backfill, bound as `<Model>.DomainBackfill`), Durable Object classes and bindings with dotted names (`<Model>.<View>View`), a `Cloudflare.Domain.Backfill` resource that waits on that Workflow through Cloudflare's Workflows API, and, on a view-version bump, a migration deleting the old generation's classes. celld 0.6.3 runs Workflows and resolves Durable Object classes by string key, but refuses a binding name that isn't a JavaScript identifier, has no deleted-class migration of its own, and has no Workflows API a deploy could drive. This records how the Alchemy provider deploys each, within what celld supports.

## Decision

- **Workflows live in their Worker.** A Workflow is identity-only, like a Queue Consumer: nothing is written on create and delete is a no-op. The declaring Worker's Artifact carries it as an entry of its celld `workflows` list, `{name, binding, class_name, script_name}`, with `script_name` always that Worker. celld keeps each instance as cells of a hidden per-script class in the App's Prefix, so instance data follows the App's data ownership (ADR 0002) and goes with its Prefix (ADR 0007). What celld can't honor (`limits`, `schedules`, `jurisdiction`, a binding whose `scriptName` names another Worker) is refused at plan time, naming the prop; another Worker reaches a Workflow over RPC through its host. Removing a Workflow, or renaming it, warns at plan time: its instances error on their next activation and their data stays in the Prefix.
- **Retiring a class keeps its data.** A `deleted_classes` migration step is accepted by leaving the class out of the Worker's celld `durable_objects` and `migrations`; celld then has no class to route to, and its objects stay in the App's Prefix. The Worker's `organism` attributes record the retired classes, so a later plan warns which classes a deploy retires and recognises one hosted again, which serves the kept objects again. Renames and transfers stay refused, since celld can't move a class's objects.
- **Dotted Durable Object names.** A Durable Object binding needs only a non-empty name outside the reserved `__ORGANISM_` prefix, since celld resolves it by string key; every binding type celld validates still needs an identifier. The generated entry exports each Durable Object and Workflow class through a local class under a quoted alias (`export { OrganismClass0 as "Model.View" }`), reading the user's class by string key, as Alchemy's own entry does.
- **Dotted Workflow bindings go through an alias.** celld refuses a Workflow binding name that isn't an identifier, so such a binding deploys under the reserved, deterministic `__ORGANISM_WF_` plus a 16-hex-digit SHA-256 prefix of its name, and the Worker records the map from each name to its alias as the reserved plain var `__ORGANISM_ALIASES`. The Entry wrapper's env view answers a dotted name through that map and hides every `__ORGANISM_` key, in handler `env`, the importable `env` of `cloudflare:workers`, and Durable Object and Workflow `env`.
- **Domain's backfill is a stub.** `Organism.providers()` also provides Domain's provider collection (its `Domain.Cloudflare` tag) with a provider for `Cloudflare.Domain.Backfill` that calls nothing and reports complete at once, so a stack deploying a Domain model swaps both `Cloudflare.providers()` and `DomainCloudflare.providers()` for it. The tag and the resource are declared by their keys, so the package depends on `@alchemy.run/domain` only for its tests. Domain's runtime then starts each new consumer's run on the model's first call in each isolate, as it does wherever no deploy-time job runs it, and `atLeast` reads wait for it. The plan (and, for a first deploy, whose backfill props wait on its Worker, the deploy) warns whenever a deploy gives the backfill new targets: plain reads right after it may miss history. `alchemy dev` uses Domain's own local provider, imported only in local mode. Domain's backfill Workflow itself deploys as any Workflow does.

## Considered Options

- **A waiting backfill through workflow-instance endpoints.** The deploy would create an instance of the model's backfill Workflow through organismd and poll its steps, as Domain's own provider does on Cloudflare. It needs organismd routes for Workflow instances; left for a follow-up.
- **Deleting a retired class's data.** celld has no migration that purges a class, and a retirement that keeps data is reversible; a later purge feature can delete it.
- **Refusing dotted Workflow bindings.** Every Domain model binds one, so the coordinator stack couldn't deploy.
- **Depending on `@alchemy.run/domain` at runtime.** Every stack would install it, and its Cloudflare module's dependencies, for a resource only Domain stacks declare.

## Consequences

- Retired classes and removed Workflows keep their data in the App's Prefix indefinitely, until a purge feature exists.
- After a deploy that adds or rebuilds a view, plain reads may be incomplete until its catch-up finishes; consistency-sensitive reads must use `atLeast`.
- A first deploy's plan shows no backfill warning, since Alchemy reads no resource whose props wait on another; the deploy prints it.
- A later Alchemy release must recheck Domain's Backfill resource type and props, its collection tag's key, and the dotted names it declares; Alchemy and `@alchemy.run/domain` are pinned to the same exact version.
