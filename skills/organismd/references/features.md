# Feature constraints

## Worker configuration and secrets

Put Worker bindings and values in `Cloudflare.Worker`'s `env` or stock Alchemy binding layers, not `organism.nodeEnv`. The latter is the App's `env`, compatibility metadata on workerd that the Worker cannot read as its own environment.

- Strings become plain vars; structured values are native `{type: "json"}` bindings (the Entry wrapper only adds the console tag).
- `effect/Redacted` values become native text bindings. Acquire the value from the application's existing secret provider or a redacted Effect config value, never a source-code literal.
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

App secrets (native `text`/`json`/`cryptoKey` bindings in the App Config) need a persistent age X25519 identity: use `secrets.identityFile` (`age-keygen -o <file>` writes one; keep it 0600), or an empty `secrets` object with the systemd credential `organism-secrets-identity` (`LoadCredential=`). organismd refuses `ORGANISM_SECRETS_IDENTITY` in its environment. Keep and back up the identity securely; replacement hosts need it to open sealed App secrets and Redacted State. The secret broker, App tokens and `PUT /apps/{name}/secrets` are removed; remove `secrets.listen` from older configs. A secret's value never enters the App Config, so it is excluded from its Version.

A rotation changes the Worker's input and takes effect on its next successful Commit. Read the bindings from workerd's environment and verify rotation without returning or logging the value.

## Data bindings, crons, and assets

Use stock Alchemy Workers bindings for KV, D1, R2, Queue producers/consumers, and Durable Objects. The provider translates them into the App Config organismd generates for workerd; it does not provision real Cloudflare resources. Data lives under each App's Prefix even when two Apps reference the same resource declaration.

- Queue consumers must target a Worker the stack deploys (one a root of its App reaches). Multiple consumers of the same queue are refused, as is a consumer whose queue (or dead-letter queue) is fed by a Worker of another App: each App has its own copy of a queue, so join them with a service binding before the first deploy, or consume in the sending App.
- Durable Object classes must be hosted by the Worker binding them, and stay keyed by that Worker's script name. Cross-Worker classes (`Counter.from(WorkerA)`), two Workers of one App hosting the same class, are refused. Renames and same-App transfers are carried, and a class a Worker stops hosting is retired.
- Keep the application's scheduled handlers and stock cron declarations on any Worker. The App Config dispatches each cron to the Worker declaring it; there is no router fan-out.

## Dynamic Workers

Bind a Worker Loader with `LOADER: Cloudflare.Workers.WorkerLoader()` in `Cloudflare.Worker`'s `env`; the provider emits it as a `worker_loaders` entry. `env.LOADER.get(id, getCode)` and `env.LOADER.load(code)` compile the code into a separate V8 isolate in the same process as the loader, on the same Instance. The loaded Worker has no bindings of its own (no data bindings, vars, secrets or loader): it reaches only the `env` its `WorkerCode` passes, and capability calls run back in the loader's isolate. The isolate is not a kernel boundary.

## Worker Access

A stock Worker's `access: { policies: [...] }` narrows existing tailnet grants after the App Router selects the destination Worker. Use allow policies with local Access Policy and Group declarations; this does not manage Cloudflare Access Applications, issue JWTs, enable public login or restrict internal service bindings. Worker Access is separate from daemon API tokens. See [ADR 0022](https://github.com/wyattjoh/organismd/blob/main/docs/adr/0022-worker-access-policies.md) for supported selectors and capability claims.

Gated Instances require Landlock and a loopback origin. Landlock confines Instances, not other host processes. Any process on the host that can connect to an Instance port can forge `Tailscale-User-*`; trust the host and use firewall rules to fence Instance ports from other local users.

Worker-owned WebSocket upgrades pass through the generated router, so gated and multi-Worker Apps need no Durable Object workaround (ADR 0022).

## Reply compression

The App's router compresses replies, assets included; there is no setting (ADR 0037).

- Types, by `Content-Type` without parameters and case: `text/*` except `text/event-stream`, `application/json`, `application/javascript`, `application/xml`, `application/wasm`, and any type ending `+json` or `+xml`.
- Never compressed: a reply to `HEAD`, a WebSocket upgrade, a reply workerd reports as bodyless (204, 205, 304), status 206, a type not listed above, a reply that already has a `Content-Encoding` (`identity` too), and one whose `Cache-Control` has `no-transform`.
- A declared `Content-Length` under 1024 bytes is sent plain, without `Vary`. A reply with no declared length is compressed whatever its size, an empty one included (`new Response(null)` with status 200 or 302 is one). A string or `Response.json()` body declares none unless the Worker sets `Content-Length`, so small ones are compressed too.
- Every other reply of a listed type gets `Vary: Accept-Encoding`, added unless `Vary` already has it or `*`, even when it is then sent plain.
- `Accept-Encoding`: `br` or `gzip`, whichever has the higher `q`; `br` wins a tie. `*` covers a coding not listed. An entry with an unreadable `q` accepts nothing. The reply is plain if the best `q` is 0 or below a listed `identity`'s, or there is no header. zstd is not offered.
- An encoded reply has no `Content-Length`, and a strong `ETag` becomes weak (`W/"…"`). So `If-Match` with it fails, and a Worker must compare `If-None-Match` weakly.
- Output is flushed after every read of the Worker's body, so streamed chunks arrive as written. Many tiny chunks compress poorly; join them where latency allows.
- A client that leaves a quiet stream is not noticed until the Worker writes again.
- Each reply in flight holds an encoder within the App's memory Ceiling: up to a few MB for a long Brotli stream.
- A reply that mixes a secret with text an attacker controls is open to BREACH; send it with `Cache-Control: no-transform`.

## Service bindings and Apps

Workers joined by service bindings, in either direction and transitively, deploy as one App: `Cloudflare.Workers.bindWorker(Greeter)`, `Cloudflare.Workers.Fetch`, or a Worker in an async Worker's `env` (`GREETER: greeter`, or `Cloudflare.WorkerEntrypoint(greeter, "Named")` for a named `WorkerEntrypoint`). Fetch and RPC work as on Cloudflare; only plain data crosses an RPC call (no stubs, functions, `RpcTarget` or streams), and entrypoint `props` are refused. The Workers of one App share its Instance, Prefix and data bindings: a KV, D1, R2 or Queue bound from two of them is one dataset. Commit bindings belong to a specific Worker script.

- The App is named after its primary Worker, the Worker no other binds (with several such roots, the one whose logical ID sorts first), and keeps that name as Workers join it. The roots Commit every Worker at once, so a change to a callee alone still deploys.
- A service binding must reach a Worker of the same stack. A deployed Worker never moves to another App: a plan adding a binding that joins two deployed Apps, or removing a binding or Worker that splits one, is refused, naming the Workers and the binding.
- Removing a Worker from the stack detaches it at its App's next Commit; destroying the App's last Worker deletes the App and its Prefix.
- Each Worker with `workersDev` on (the default) is reached at its own Service, by its script name; requests naming no Worker go to the primary Worker. Set `workersDev: false` on a Worker only other Workers call. The router behind this is the generated `__organism-router` service in the App Config (Host routing, Access gate, `limits.maxRequestBodyBytes`), not a deployed script. A Worker that forwards a request body with no `Content-Length` to a Durable Object or another Worker with `fetch` can hand it a cut-off body as a complete one; require a `Content-Length`, pass the stream over RPC, or read it first (ADR 0026).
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
- Static assets use the Worker's `assets` configuration, or a Website's build output. Prefer `assets.runWorkerFirst` over unsupported `serveDirectly`. A Worker with no server code (no `main`, or a Vite or StaticSite build emitting only client assets) deploys as an asset-only Worker. The provider stages asset bodies and organismd generates the assets service in the App Config.

Run the Alchemy plan after adapting bindings. Do not reinterpret unsupported Cloudflare options as supported just because TypeScript accepts them. If exact binding syntax is uncertain, inspect the pinned dependency and the checkout's `packages/alchemy/test/stack/{bindings,member-bindings,component,roots,queues,assets}.test.ts` examples.

## Build and unsupported features

The provider always builds the Worker into exactly one JavaScript module plus optional wasm, including dynamic imports. Split JavaScript chunks and `bundle: false` are refused. Fix the source/build configuration rather than uploading chunks manually.

A Worker under the default sandbox can't connect to any port in the daemon's `portRange`, to its TCP API's port or to its `public.pingap.listen` port, on any host; only Apps the daemon's `sandbox.apiApps` names reach the API. UDP and other outbound TCP are unaffected. App Worker outbound is public, private and local network with TLS; link-local and cloud metadata addresses are always denied.

`Cloudflare.Website.Vite` (TanStack Start, React Router, Foldkit, Vite SPAs), `Cloudflare.Website.Astro` and `Cloudflare.Website.StaticSite` build through Alchemy's own source providers, as on Cloudflare, and are collapsed into one module; `VITE_`-prefixed plain vars can be inlined into the client bundle; Redacted values never enter the build. Astro needs `@alchemy.run/frontend-frameworks` at the same version as `alchemy`, and `astro` 7; its build sees only plain vars. Other Website kinds (Nuxt, SvelteKit, Next.js, …) are refused at plan time, naming the kind.

Worker routes, `domain.redirects` and zone props, versions and previews, Access rules, tail consumers, and Python Workers are not supported. The provider is not a Cloudflare API emulator or a generic Node.js application host.

For an exact refusal, inspect `packages/alchemy/src/checks.ts`, `bindings.ts`, and the failing plan's message in the organismd checkout. Keep valid options narrow rather than removing capability checks or assuming the full Cloudflare feature set.

## Known limitations

- Assets Range requests answer 200 with the full body, not 206 (INFRA-482).
- A Worker's console output is not yet captured in `GET /apps/{name}/logs` or the console (INFRA-483).
- `alchemy plan --detailed` can display raw/JWK `SecretKey` material, because Alchemy renders desired props outside the provider (INFRA-466).

## Containers

Containers are not supported: a stock `Cloudflare.Container` is refused at plan time ("Containers are not supported by the Organism workerd runtime"). Containers were dropped with the move to stock workerd (ADR 0023).
