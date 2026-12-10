# Feature constraints

## Worker configuration and secrets

Put Worker bindings and values in `Cloudflare.Worker`'s `env` or stock Alchemy binding layers, not `organism.nodeEnv`. The latter passes environment variables to celld's Node process, which the Worker cannot read as its own environment.

- Strings become plain vars; structured values are delivered through the Entry wrapper as parsed JSON.
- `effect/Redacted` values become Brokered secrets. Acquire the value from the application's existing secret provider or a redacted Effect config value, never a source-code literal.
- Names starting with `__ORGANISM_` are reserved.

For an environment-backed secret in the stack's existing `Effect.gen`:

```ts
// Additional import at the top of alchemy.run.ts:
import * as Config from "effect/Config";

// Inside Effect.gen, before defining the Worker:
const apiKey = yield * Config.Redacted("API_KEY");
// Include in that Worker's props:
// env: { API_KEY: apiKey }
```

The daemon needs `secrets.listen` on a fixed loopback address, for example `127.0.0.1:8082`, and a persistent age X25519 identity in a file: the file `secrets.identityFile` names (`age-keygen -o <file>` writes one; keep it 0600), or, when that is unset, the systemd credential `organism-secrets-identity` (`LoadCredential=`). organismd refuses to start with the identity in `ORGANISM_SECRETS_IDENTITY`. Add the broker config only after confirming the daemon change. Keep and back up the identity securely; replacement hosts need it to decrypt the bucket's secrets. Preserve the listener address because its URL is embedded in Deployments.

The Entry wrapper fetches Brokered secrets before handlers and Durable Object methods run. Read them there, not at module scope or in a synchronous Durable Object constructor. Rotation changes the Worker's input and requires another deployment; verify behavior without returning or logging the secret. Superseded token cleanup can be retried by the next deployment if `revokePending` is reported.

## Data bindings, crons, and assets

Use stock Alchemy Workers bindings for KV, D1, R2, Queue producers/consumers, and Durable Objects. The provider translates them into celld configuration; it does not provision real Cloudflare resources. Data lives under each App's Prefix even when two Apps reference the same resource declaration.

- Queue consumers must target a Worker the stack deploys (one a root of its App reaches). Multiple consumers of the same queue are refused.
- Durable Object classes must be hosted by the Worker binding them, and stay keyed by that Worker's script name. Cross-Worker classes (`Counter.from(WorkerA)`), two Workers of one App hosting the same class, and class renames/deletes/transfers are refused.
- Keep the application's scheduled handlers and stock cron declarations on any Worker. In an App with more than one Worker, the generated router declares every Worker's crons and runs each on every Worker declaring it, two Workers with one expression both; a Worker can't export or bind an entrypoint named `__OrganismScheduled`, which organism reserves for this.

## Dynamic Workers

Bind a Worker Loader with `LOADER: Cloudflare.Workers.WorkerLoader()` in `Cloudflare.Worker`'s `env`; the provider emits it as a celld `worker_loaders` entry. `env.LOADER.get(id, getCode)` and `env.LOADER.load(code)` compile the code into a separate V8 isolate in the same process as the loader, on the same Node. The loaded Worker has no bindings of its own (no data bindings, vars, secrets or loader): it reaches only the `env` its `WorkerCode` passes, and capability calls run back in the loader's isolate. The isolate is not a kernel boundary.

## Worker Access

A stock Worker's `access: { policies: [...] }` narrows existing tailnet grants after the App Router selects the destination Worker. Use allow policies with local Access Policy and Group declarations; this does not manage Cloudflare Access Applications, issue JWTs, enable public login or restrict internal service bindings. Worker Access is separate from daemon API tokens. See [ADR 0022](../../../docs/adr/0022-worker-access-policies.md) for supported selectors and capability claims.

Gated Nodes require Landlock and a loopback origin. Landlock confines Nodes, not other host processes. Any process on the host that can connect to a Node port can forge `Tailscale-User-*`; trust the host and use firewall rules to fence Node ports from other local users.

Keep WebSockets in Durable Objects for gated Workers and all members of multi-Worker Apps: celld 0.6.3 drops Worker-owned upgrades when the App Router forwards through a service binding (f74).

## Service bindings and Apps

Workers joined by service bindings, in either direction and transitively, deploy as one App: `Cloudflare.Workers.bindWorker(Greeter)`, `Cloudflare.Workers.Fetch`, or a Worker in an async Worker's `env` (`GREETER: greeter`, or `Cloudflare.WorkerEntrypoint(greeter, "Named")` for a named `WorkerEntrypoint`). Fetch and RPC work as on Cloudflare; only plain data crosses an RPC call (no stubs, functions, `RpcTarget` or streams), and entrypoint `props` are refused. The Workers of one App share its Node, Prefix, data bindings and Brokered secrets: a KV, D1, R2 or Queue bound from two of them is one dataset, and two may share a secret name only with one value.

- The App is named after its anchor, the Worker no other binds (with several such roots, the one whose logical ID sorts first), and keeps that name as Workers join it. The roots Commit every Worker at once, so a change to a callee alone still deploys.
- A service binding must reach a Worker of the same stack. A deployed Worker never moves to another App: a plan adding a binding that joins two deployed Apps, or removing a binding or Worker that splits one, is refused, naming the Workers and the binding.
- Removing a Worker from the stack detaches it at its App's next Commit; destroying the App's last Worker deletes the App and its Prefix.
- Each Worker with `workersDev` on (the default) is reached at its own Service, by its script name; requests naming no Worker go to the anchor. Set `workersDev: false` on a Worker only other Workers call. The router behind this deploys under the reserved script `organism-router`, which no Worker of the App may be named.
- A frontend with a backend is two Workers of one App. The console, for example, is a private Vite Website its Worker binds and serves beside its own API:

```ts
// site.ts: built by Alchemy, reached only through the Worker's binding
export default Cloudflare.Website.Vite("Site", {
  assets: { notFoundHandling: "single-page-application" },
  workersDev: false,
});

// worker.ts props: the Worker answers /api/* and forwards the rest to SITE
env: { SITE: yield* Site },
```
- To use another Worker's Durable Object, expose RPC methods on the hosting Worker that use it, and call them through `bindWorker`:

```ts
// WorkerA hosts Counter and exposes it over RPC
export class WorkerA extends Cloudflare.Worker<
  WorkerA,
  { increment: (name: string) => Effect.Effect<number> }
>()("WorkerA") {}
// WorkerA.make(...): const counters = yield* Counter;
//   return { increment: (name) => counters.getByName(name).increment() };

// WorkerB calls WorkerA, not Counter
const a = yield* Cloudflare.Workers.bindWorker(WorkerA);
const value = yield* a.increment("foo");
```
- Static assets use the Worker's `assets` configuration, or a Website's build output. Prefer `assets.runWorkerFirst` over unsupported `serveDirectly`. A Worker with no server code (no `main`, or a Vite or StaticSite build emitting only client assets) deploys as celld's asset-only project when it is alone in its App; in a routed App it serves its assets ahead of its code and ignores `runWorkerFirst` (a known gap). The provider stages asset bodies and celld builds the asset index.

Run the Alchemy plan after adapting bindings. Do not reinterpret unsupported Cloudflare options as supported just because TypeScript accepts them. If exact binding syntax is uncertain, inspect the pinned dependency and the checkout's `packages/alchemy/test/stack/{bindings,member-bindings,component,roots,queues,assets}.test.ts` examples.

## Build and unsupported features

The provider always builds the Worker into exactly one JavaScript module plus optional wasm, including dynamic imports. Split JavaScript chunks and `bundle: false` are refused. Fix the source/build configuration rather than uploading chunks manually.

A Worker under the default sandbox can't connect to any port in the daemon's `celld.portRange` or to its TCP API's port, on any host; only Apps the daemon's `sandbox.apiApps` names reach the API. UDP and other outbound TCP are unaffected.

`Cloudflare.Website.Vite` (TanStack Start, React Router, Foldkit, Vite SPAs), `Cloudflare.Website.Astro` and `Cloudflare.Website.StaticSite` build through Alchemy's own source providers, as on Cloudflare, and are collapsed into one module; `VITE_`-prefixed values are inlined into the client bundle. Astro needs `@alchemy.run/frontend-frameworks` at the same version as `alchemy`, and `astro` 7; its build sees only plain vars and `PUBLIC_`-prefixed secrets. Other Website kinds (Nuxt, SvelteKit, Next.js, …) are refused at plan time, naming the kind.

Worker routes, `domain.redirects` and zone props, versions and previews, Access rules, tail consumers, Workflows, and Python Workers are not supported. The provider is not a Cloudflare API emulator or a generic Node.js application host.

For an exact refusal, inspect `packages/alchemy/src/checks.ts`, `bindings.ts`, and the failing plan's message in the organismd checkout. Keep valid options narrow rather than removing capability checks or assuming the full Cloudflare feature set.

## Containers (experimental)

Containers still deploy through a Worker, with a stock `Cloudflare.Container` bound to a Durable Object class hosted by that Worker. They are not an alternate path for deploying an arbitrary Compose application.

The organismd host needs a reachable rootful Docker or Podman engine and registry credentials for private images. Supply an already-built image reference the host can pull; local Dockerfiles, local images/file paths, Effect-program image builds, and Cloudflare's container registry are refused. Prefer an immutable digest. Confirm publishing an image separately if required; deployment instructions do not grant registry-write permission.

An Organism whose Nodes run under the default Landlock sandbox (`GET /status` reports `sandbox.mode` `landlock`) refuses a container Commit with 409; container Apps need an Organism with `sandbox.mode` `none`, which is the operator's decision. Engine settings live in the daemon's global `containers` config, not `organism.nodeEnv`. Size the Node's memory for its containers and celld headroom, and allow time for image pull/save/upload within `celld.deployTimeoutSeconds`. Inspect the checkout's `packages/alchemy/src/containers.ts`, `.claude/rules/containers.md`, and `packages/alchemy/test/stack/containers.test.ts` before proposing container-specific settings.
