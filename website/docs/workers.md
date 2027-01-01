# Workers

Organism runs stock `Cloudflare.Worker` and `Cloudflare.Website.*` resources from an Alchemy stack on workerd, the open-source runtime behind Cloudflare Workers.

## Declare a worker

```ts
// alchemy.run.ts
import * as Alchemy from "alchemy";
import * as Cloudflare from "@alchemy.run/cloudflare";
import * as Effect from "effect/Effect";
import * as Organism from "@wyattjoh/organism-alchemy";

export default Alchemy.Stack(
  "Shop",
  { providers: Organism.providers(), state: Organism.state() },
  Effect.gen(function* () {
    const api = yield* Cloudflare.Worker("Api", {
      main: "./src/api.ts",
      compatibility: { date: "2026-09-01" },
    });
    return { url: api.url };
  }),
);
```

Module workers and Effect-native workers both work. The build must produce one JavaScript module, plus any WebAssembly modules. Split bundles and Python workers are refused.

## Bound workers become one app

Workers joined by service bindings deploy together as one [app](/docs/architecture), in one process:

```ts
const greeter = yield* Cloudflare.Worker("Greeter", { main: "./src/greeter.ts" });

const api = yield* Cloudflare.Worker("Api", {
  main: "./src/api.ts",
  env: {
    GREETER: greeter,
    ADMIN: Cloudflare.WorkerEntrypoint(greeter, "Admin"),
  },
});
```

`fetch()`, RPC methods, named entrypoints and Alchemy's `bindWorker` all work. The grouping has consequences that Cloudflare does not have:

- **Members share a fate.** They share deploys, memory, crashes and a [security boundary](/docs/security).
- **Data does not cross apps.** Members that bind the same KV namespace, D1 database, R2 bucket or queue see the same data. Workers in different apps each get a separate, private copy, and the plan warns about this. It refuses a queue that one app sends to and another consumes.
- **Grouping is fixed once deployed.** A change that would join two deployed apps, or split one, is refused.
- **Bindings stay inside the stack.** A service binding to a worker declared elsewhere is refused.
<!-- agents -->
- **A group needs an entry worker.** Every member must be reachable from a worker that no other member binds. Workers that only bind each other in a circle do not deploy.
<!-- /agents -->

A deployed worker's pinned `name` cannot change.

## Process and restarts

An app's JavaScript runs on one thread. Module-level variables are lost at every deploy and restart.

Every deploy replaces the process. Long downloads, streaming responses and WebSockets can be cut, so clients should reconnect. Some deploys also cause a brief outage. See [Deploys](/docs/deploys).

## Limits

The [memory limit](/docs/resources) covers the whole app, and an app that exceeds it is killed and restarted. Set it on any member with `organism: { memoryMb: 256 }`.

There is no CPU limit, so a busy loop in one worker blocks every worker in the app, until the daemon [restarts it](/docs/resources#cpu).<!-- agents --> A request that declares a body over 1 GiB receives status 413. A body that does not declare its length is cut off at that size, and [forwarding one needs care](/docs/resources#request-size). The operator can lower the limit with `limits.maxRequestBodyBytes`.<!-- /agents -->

## Compression

Organism compresses text replies such as HTML, JSON, JavaScript, CSS and SVG with Brotli or gzip, as the client asks. Streamed replies still arrive as your worker writes them. There is nothing to configure.

A compressed reply can leak a secret through its length if it also repeats text an attacker chose ([BREACH](https://www.breachattack.com/)). Send such a reply with `Cache-Control: no-transform`, which leaves it as it is.

<!-- agents -->
Replies under 1 KB that declare their length, partial (206) replies, `text/event-stream`, replies that already have a `Content-Encoding`, and types that are not text, JSON, XML, JavaScript or WebAssembly are sent as they are. A compressed reply has no `Content-Length`, and its strong `ETag` becomes weak, so `If-Match` with it fails: compare `If-None-Match` weakly. A string or `Response.json()` reply declares no length unless you set `Content-Length`, so small ones are compressed too. zstd is not offered. Each reply in flight uses some of the app's memory limit, up to a few MB for a long stream.
<!-- /agents -->

## Compatibility dates and Node.js

The compatibility date and flags go to workerd unchanged. Without a date, you get Alchemy's default. The date cannot be in the future or later than the bundled workerd supports, so a very recent date can require an Organism upgrade.

`nodejs_compat` is normally on. Add `no_nodejs_compat` to opt out.<!-- agents --> An ordinary worker with a date before 2024-09-23 does not get it automatically.<!-- /agents -->

<!-- agents -->
Experimental compatibility flags are accepted, although Cloudflare refuses them in production. Avoid them if the same code must also run there.
<!-- /agents -->

## Outbound fetch

A worker can call `fetch()` on the public internet, on private networks such as `http://192.168.1.20`, and on the host's loopback address. HTTPS trusts public certificate authorities only, not a private one.

Link-local and common cloud metadata addresses are always blocked. Only the Linux sandbox keeps a worker away from other apps and the Organism API. See [Security](/docs/security) before you run code you do not trust.

<!-- agents -->
## Dynamic workers

A worker can load code at run time through a Worker Loader binding, `env: { LOADER: Cloudflare.Workers.WorkerLoader() }`:

```ts
const worker = env.LOADER.get("sum", () => ({
  compatibilityDate: "2026-09-01",
  mainModule: "sum.js",
  modules: { "sum.js": "export default { fetch: () => new Response('5050') }" },
}));
return worker.getEntrypoint().fetch(request);
```

Loaded code shares the app's process and memory limit. Do not treat it as a strong boundary for hostile code.
<!-- /agents -->

## Differences from Cloudflare

- `caches.default` and `caches.open()` fail with `No Cache was configured`.
- `console.log` output is [not collected](/docs/observability).
- Some bindings and worker settings are refused or ignored. [Compatibility](/docs/compatibility) lists them.
