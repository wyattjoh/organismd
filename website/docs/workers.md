# Workers

Organism runs stock Cloudflare `Cloudflare.Worker` and `Cloudflare.Website.*` resources from an Alchemy stack. Your worker runs on workerd, the open-source runtime behind Cloudflare Workers. Organism builds the worker, generates workerd's configuration, starts the process and routes requests to it.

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

```ts
// src/api.ts
export default {
  fetch(request: Request) {
    return new Response("Hello from " + new URL(request.url).pathname);
  },
};
```

Ordinary module workers and Alchemy's Effect-native workers both work. The build must produce one JavaScript module, plus any WebAssembly modules. Split bundles and Python workers are refused.

## Bound workers become one app

An **app** is the unit Organism runs: one workerd process, one private area of the storage bucket, and one deployment. Workers joined by service bindings, directly or through other workers, deploy together as one app. A worker with no service bindings is an app of its own.

```ts
const greeter = yield* Cloudflare.Worker("Greeter", {
  main: "./src/greeter.ts",
  compatibility: { date: "2026-09-01" },
});

const api = yield* Cloudflare.Worker("Api", {
  main: "./src/api.ts",
  compatibility: { date: "2026-09-01" },
  env: {
    GREETER: greeter,
    ADMIN: Cloudflare.WorkerEntrypoint(greeter, "Admin"),
  },
});
```

Here `Api` and `Greeter` share a process. `env.GREETER.fetch()`, RPC methods and named entrypoints all work, and so does Alchemy's `bindWorker`. If both workers bind the same KV namespace, D1 database, R2 bucket or queue, they see the same data.

This grouping has consequences that Cloudflare does not have:

- **Deploys are atomic for the app.** Changing one member replaces the process for all of them.
- **Members share a fate.** They share memory, a crash, and a security boundary. See [Security](/docs/security).
- **Data does not cross apps.** Two workers that bind the same KV namespace but have no service binding between them each get a separate, private copy. The plan warns about this.
- **Grouping is fixed once deployed.** A binding that would join two deployed apps, or a removal that would split one, is refused, because data cannot follow a worker to another app.
- **Bindings stay inside the stack.** A service binding to a worker declared elsewhere is refused.
- **A group needs an entry worker.** At least one worker must be bound by no other, and every member must be reachable from such a worker. Workers that only bind each other in a circle do not deploy.

The app takes its name from its anchor worker, which is the worker no other member binds. If there are several, it is the one whose logical ID sorts first. The name does not change afterwards. A deployed worker's pinned `name` cannot change either, because its Durable Object data is tied to it.

## Process and restarts

Each app runs as a single workerd process on one host. There are no edge locations and no replicas, so `placement` has no effect. workerd runs JavaScript on one thread by default, so plan for about one CPU core per app.

workerd cannot reload its configuration. A deploy therefore starts a new process beside the old one, waits for it to be ready, moves traffic, and then stops the old one. Most deploys accept new requests throughout, but the old process has a short time to finish its work:

- Work inside a Durable Object that is being handed over is cancelled after about one second.
- Remaining connections close shortly before a two-second deadline.

Long downloads, streaming responses and WebSockets on the old process can therefore be cut by a deploy. Clients should reconnect. Renaming a Durable Object class, or adding and removing workers in the same deploy, stops the old process first and causes a brief outage.

If the process crashes, Organism restarts it after one second. The delay doubles on repeated crashes, up to one minute. Module-level variables are lost at every restart. [Deploys](/docs/deploys) covers the full sequence.

## Limits

workerd's open-source build does not enforce Cloudflare's CPU-time or per-isolate memory limits. Organism instead limits the memory of the whole app through Linux control groups. An app that exceeds its limit is killed and restarted. You can set the limit on any member:

```ts
organism: { memoryMb: 256 },
```

There is no CPU limit. A busy loop in one worker blocks every worker in the app. Alchemy's `limits` prop has no effect and produces a warning. Request bodies are capped at 1 GiB unless the operator lowers `limits.maxRequestBodyBytes`; larger requests receive status 413.

## Compatibility dates and Node.js

The compatibility date and flags go to workerd unchanged, and workerd decides what they mean. If you set no date, you get Alchemy's default. The date cannot be in the future or later than the newest date the bundled workerd supports, so a very recent date can require an Organism upgrade first.

Node.js support comes from workerd. `nodejs_compat` is on by default in normal use: the provider adds the flag, or your compatibility date already implies it. Add `no_nodejs_compat` to opt out. An ordinary worker with a date before 2024-09-23 does not get it automatically. Node.js APIs that workerd lacks are also missing here.

workerd runs in experimental mode, because its clustered storage needs it. Experimental compatibility flags are therefore accepted, even though Cloudflare would refuse them in production. Avoid them if the same code must also run on Cloudflare.

## Outbound fetch

A worker can call `fetch()` on the public internet, on private networks and on the host's loopback address. This differs from Cloudflare, and it is what lets a homelab worker reach a service at an address such as `http://192.168.1.20`. HTTPS uses the public certificate authorities, so a private certificate authority is not trusted.

Link-local addresses and common cloud metadata addresses are always blocked. Other apps and the Organism API are kept apart by the Linux sandbox, when it is enabled. See [Security](/docs/security) before you run code you do not trust.

## Dynamic workers

A worker can load code at run time through a Worker Loader binding:

```ts
env: { LOADER: Cloudflare.Workers.WorkerLoader() },
```

```ts
const worker = env.LOADER.get("sum", () => ({
  compatibilityDate: "2026-09-01",
  mainModule: "sum.js",
  modules: { "sum.js": "export default { fetch: () => new Response('5050') }" },
}));
return worker.getEntrypoint().fetch(request);
```

Loaded code runs in its own isolate, but in the same process as the app and under the same memory limit. Do not treat it as a strong boundary for hostile code.

## Differences from Cloudflare

- `caches.default` and `caches.open()` have no backing store. Using them fails with `No Cache was configured`.
- Unsupported binding types, such as Workers AI, are refused at plan time and named.
- `routes`, `version`, `preview`, `tailConsumers` and `streamingTailConsumers` are refused. Use `domain` for a [public hostname](/docs/public-hostnames).
- `logpush`, `observability`, `cache`, `limits`, `placement` and `codeUpdateStrategy` are ignored with a warning.
- Cloudflare Containers are refused.
- Output from `console.log` is not currently collected. See [Observability](/docs/observability).

Related pages: [Static assets](/docs/static-assets), [Secrets](/docs/secrets), [Durable Objects](/docs/durable-objects) and [Compatibility](/docs/compatibility).
