---
status: accepted
---

# The Worker is the deploy unit; `Organism.App` is removed

Supersedes [ADR 0003](0003-alchemy-provider-swap.md) and amends ADRs [0010](0010-services-proxy-to-one-node.md), [0011](0011-landlock-node-sandbox-and-public-endpoint.md) and [0012](0012-worker-services-through-a-router.md).

ADR 0003 let a stack swap Cloudflare's providers for an Organism's, but only by adding `Organism.App`, an organism-only resource that Committed its Workers and carried the App's URLs, exposure and settings. A stack written for Cloudflare therefore didn't deploy unchanged: it had to declare an App, read URLs from it, and re-express `domain`, `workersDev` and `Worker.URL` in organism-only props. We removed `Organism.App`. As on Cloudflare, the Worker is now the deploy unit, and a stack targets an Organism by swapping only `providers` and `state`.

- **Grouping.** Each connected component of the stack's service-binding graph (bindings in either direction, transitively) is one App: one Fleet, Node and Prefix. A lone Worker is a component of one. Workers that bind each other keep sharing a Node, Prefix and data, as Co-hosted Workers did, with nothing to declare.
- **Anchor and name.** A component's roots are the Workers no other member binds. The anchor is its single root, or else the root whose logical ID sorts first, and the App is named after the anchor's script name. The name is sticky: every member records it, and once any member is deployed the App keeps that name, so adding Workers or bindings never moves its Prefix. If the anchor is removed and the others stay joined, the App keeps its name, and the root sorting first takes over the Hosts naming no Worker.
- **Commit.** Each Worker stages its own Artifact. A root reconciles after every Worker it reaches, so it Commits the whole component at once: every member under its own script, with its own exposure, and the router (ADR 0012) when there is more than one. When a component has several roots, the roots this deploy reconciles meet in a per-command coordinator, and the last to arrive Commits for all of them, so a component is Committed once per deploy. A change to a callee alone still Commits its App: the callee plans an update, and so does every root reaching it, because a root's service binding then waits on that callee's `workerName`, which the plan leaves out of a changing Worker's stable attributes. A callee this deploy creates is new, so the roots binding it plan an update too. A callee bound by its pinned name instead of its output is ordered and planned the same way, and is refused when it waits on its caller, which would Commit first. A root also records a digest of each member it Committed (Artifact, exposure, Access policy and secrets) and plans an update when a member it reaches no longer matches, or when the App still holds a Worker the stack removed. So a success means that the App serves what the stack declares, and a deploy that stopped before its root is completed by the next one.
- **Settings.** App-wide settings (`memoryMb`, `placementWeight`, `nodeEnv`) and a Worker's own service tags move to an optional `organism` key on the Worker's props, which the package adds to Alchemy's `WorkerProps` by module augmentation and which Cloudflare's providers ignore. Any member may set an App-wide setting, and two members that disagree are refused.
- **URLs.** Cloudflare's props keep their meaning, within what an Organism serves. `workersDev`, on by default, gives the Worker its own Worker Service, named by its script name, and its own Tailscale Service on an Organism with Tailscale. `domain` and its aliases become the Worker's public hostnames. `Worker.URL` becomes a plain var holding the Worker's own URL before the build. The Worker's `url` is its public hostname, else its Service URL, both known before the App's Commit, else, for the anchor alone, its Node's loopback URL; a request there with a Host naming no Worker reaches the anchor, so another member has none. The router sends a request whose Host is one of a member's public hostnames to that member before it reads the Host's first label, since Pingap forwards the Host unchanged.
- **Builds.** Every Worker builds through Alchemy's own `Cloudflare.Workers.resolveSource`, so Vite (TanStack Start, React Router, Foldkit, SPAs), Astro and StaticSite Websites build exactly as on Cloudflare. organism then collapses the output into the single module celld deploys and adds the Entry wrapper. A Worker without server output deploys as celld's asset-only project. A Website's plan compares its source's `hash()` of its input without building, so an unchanged Website skips both its build and its App's Commit. A `main` Worker's plan builds it instead, deliberately: Alchemy's rolldown source has no input digest, and its `hash()` builds the bundle to hash it (beta.81's `makeRolldownSource` says so), so comparing it would cost the same build and the built digest is compared directly. An unchanged `main` Worker still skips its Commit.
- **Regrouping.** A deployed Worker's data lives in its App's Prefix, and nothing moves it between Prefixes. Any plan that would put a deployed Worker in another App is refused, naming the Workers and the binding: a new binding joining two deployed Apps, or a removed binding or Worker splitting one. Removing a member detaches it at the App's next Commit, which the remaining roots make in the same deploy, and deleting the last member deletes the App and its Prefix.

## API

- `POST /apps` and `PATCH /apps/{name}` take App-wide settings only. `tailscale`, `public` and `workerServices` are refused with 400 naming the field.
- `PATCH /apps/{name}` also takes an owner takeover, `{"owner", "adopt": true}`. It is accepted only under the caller's Stack lease, and a changed `owner` without `adopt` is refused with 409. For an App no stack manages, naming its current `owner` with `adopt` binds it to the lease's stack and stage (ADR 0016).
- A Commit is `{"workers", "defaultScript", "secrets"?}`. Each Worker is `{"artifact", "script", "service": {"tags"?} | null, "public": {"hostnames"} | null}`, with the router `{"artifact", "router": true}` last. `defaultScript` names the anchor's script, which receives the Hosts that name no Worker. Every Worker deploys under its own script, so the Primary Worker's aliasing to the App's name and its service-binding retargeting are gone. The old `artifacts` shape is refused with 400. [ADR 0027](0027-commit-rolls-the-app-config.md#managed-app-settings) adds optional managed App settings to the workerd Commit; standalone App PATCH and ownership takeover remain independent.
- An App's view reports exposure only per Worker, in `workers` (`service`, `public`). The App-level `tailscale`, `public` and `workerServices` fields and the Worker's `alias` are gone. A Worker's `role` is `anchor` for the one `defaultScript` names, `member` for the others and `router` for the router; `primary` and `cohosted` are gone.
- `GET /status` adds `tailscale.magicDnsSuffix` and `public.domains`, so the provider can compute a Worker's URL before building it.

## Migration

An App created by `Organism.App` moves to its Workers and keeps its Prefix, data and Durable Objects:

1. Pin the old Primary Worker's `name` to the old App name.
2. Move the App's settings onto the Worker (`organism`, `domain`, `workersDev`).
3. Run `alchemy deploy --adopt`.

The anchor finds an App of its name that someone else owns. Without `--adopt` the plan refuses, naming the App and the flag; with it, the takeover `PATCH` makes the Worker the App's owner. Old Co-hosted Workers keep their script names, which were already their `workerName`s. A stack's state still holds the `Organism.App` row its last deploy wrote, and Alchemy refuses to plan a row whose type no provider handles. The package therefore keeps a provider for that type alone: a stack can't declare one, and removing a row never deletes its App, since the row goes because the package dropped the resource, not because the user chose to delete the App. When no Worker took the App over, the deploy warns, naming the App, and leaves it to a later `--adopt` or to `organismctl app delete`.

Upgrade organismd first, then the package. organismd still reads a Registry record written before per-Worker exposure: until that App's first new Commit it keeps the App's old Services, public hostname and rollback target, and that Commit's record drops them.

## Considered Options

- **Keep `Organism.App` beside Worker-level exposure.** Two ways to say the same thing, and a stack written for Cloudflare still wouldn't deploy unchanged.
- **One App per Worker, joined only by declaration.** Service bindings between Apps would cross Prefixes and Nodes, which celld can't do, and shared data would split.
- **Let a regrouping move the Worker.** Moving a Worker's Durable Objects and storage between Prefixes is a data migration organism doesn't do. Refusing keeps data from being silently stranded.
- **Elect a single committer across roots by plan order.** Alchemy may skip a root (an upstream failure) or reconcile roots in any order. A coordinator in which the last root to arrive Commits works whatever the order.

## Consequences

- The Version stays the same on a Commit that changes only a member that isn't deployed last. celld derives the Version from the router alone, else from the anchor, so in a routed App the Version changes only with the routes.
- A Worker's script name is also its Service name and Host label, so script names, App names and Service names share one namespace on an Organism, as ADR 0012 set out for Worker Services.
- A fresh App holds no Tailscale Service until its first Commit. It used to get `svc:<app>` on create.

## Registry compatibility window

organismd keeps reading Registry records written before per-Worker Commits, deliberately and for a limited time. Such a record may carry the App-level `tailscale`, `public` and `workerServices` fields and a `deployed` Commit without `defaultScript`, whose Primary Worker deployed under the App's name. Until that App's first per-Worker Commit, organismd keeps exposing it as the record says and can roll a failed Commit back to the record's `deployed` (the old layout, with service bindings reaching the Primary Worker's own script pointed at the App's name). The first per-Worker Commit that lands clears the legacy fields. No API request reaches this code. Every piece of it is marked `REGISTRY-COMPAT (ADR 0013)` in `src/`; remove it, and make `Deployed.default_script` required, once every Registry has been migrated. `tests/tailscale.rs` and `tests/commit_race.rs` cover the restore, the kept exposure, the rollback and the clearing.

## Pinned names

ADR 0007's Replacement can no longer happen from a stack. Changing a deployed Worker's pinned `name` is refused at plan time and again in reconcile, naming the Worker, its current name and the new one. This includes a first pin on a Worker deployed under its generated name, unless the pin is that name; removing a pin keeps the name the Worker has. The sole compatibility exception is a legacy App primary whose recorded generated `workerName` was not its actual script: the old daemon deployed it under the App's name. Both plan and reconcile read same-stack/stage state through `legacyPrimaryAlias` and allow the corrective pin only when the persisted Worker identity and exactly one legacy `Organism.App` row prove that `attr.name` equals the valid pin and `props.worker.workerName` identifies this old Worker. Missing or ambiguous evidence, a cohost and an already-migrated Worker remain refused; this exception never authorizes an ownership takeover without the existing `--adopt` gate. Its App's Prefix would stay, but the Worker's Durable Object namespaces move to the new script name, which celld keys them by, so its data would be stranded. To change the name, keep the old one, or remove the Worker, which deletes its data, and deploy it again under the new name.

## Known gaps

- A routed Worker with assets serves them first and ignores `runWorkerFirst`.
- A routed asset-only Worker ignores its bindings at runtime.
- The coordinator's 5-minute wait for a root that never arrives is untested.
- An interrupted destroy can leave an App behind.
- Since Alchemy 2.0.0-beta.87 a static Astro site (`output: "static"`) deploys as an asset-only Worker: its adapter emits no server entry and the provider binds no `SESSION` KV namespace (before, it deployed as a Website with a server module, so every request ran Worker code). That puts its nested pages in celld's trailing-slash gap: celld refuses a request path ending in `/` other than `/`, so an asset-only Worker's `dir/index.html` answers 404 at `/dir/`, and `/dir` and `/dir/index.html` redirect there. `test/stack/astro.test.ts` asserts both.
- An App whose Version organismd adopted from celld (its `deployed` cleared) is exposed nowhere until its next Commit. Before this change it was exposed under its own name.
- A member that doesn't Commit its App reads the App's Version and Node port before its root Commits, so they lag by one Commit, and a first deploy records neither. Likewise a root of a multi-root App that a deploy leaves unchanged keeps the Version it recorded at its last Commit. Alchemy keeps an unchanged resource's attributes as they were, and a Worker reconciled earlier in the deploy can't take later ones, so read the App's Version from `GET /apps/{name}` or from the anchor. The `url` of either is right, since it doesn't depend on the Commit.
- An App still on a legacy record keeps its old exposure, but `GET /apps/{name}`, status and organismctl don't report it, since they report exposure only per Worker.
