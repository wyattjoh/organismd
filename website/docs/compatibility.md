# Compatibility

Organism runs real workerd, so the language, web APIs and Node.js compatibility are those of Cloudflare's open source runtime. This page lists which surrounding products and settings work when you deploy with `Organism.providers()`.

There are four results:

- **Supported**: works, with any difference noted.
- **Partial**: the main feature works, and some options don't.
- **Ignored**: the deploy continues without the setting. A few settings are dropped silently, and those are marked.
- **Refused**: the plan or deploy fails with a message that names the problem.

Most refusals appear in `alchemy plan`, before anything changes. A value that isn't known until another resource exists is checked during the deploy.

## Products

| Product | Result | Notes |
| --- | --- | --- |
| Workers | Supported | JavaScript, TypeScript and WebAssembly. See [workers](/docs/workers) |
| Python Workers | Refused | |
| Service bindings | Supported | Between workers of one stack, including named entrypoints and RPC |
| Dynamic Worker loader | Supported | |
| Durable Objects | Partial | SQLite storage. No binding to a class in another worker. See [Durable Objects](/docs/durable-objects) |
| Workflows | Partial | No `limits`, `schedules` or `jurisdiction`. See [workflows](/docs/workflows) |
| KV | Supported | One copy, no edge cache. See [KV](/docs/kv) |
| D1 | Partial | Migrations work. No replicas, import, clone or Time Travel. See [D1](/docs/d1) |
| R2 | Partial | The binding works. No public URLs, lifecycle rules, CORS or events. See [R2](/docs/r2) |
| Queues | Partial | One consumer for each queue. No delivery delay, pause or retention setting on the queue. See [queues and cron](/docs/queues-and-cron) |
| Cron triggers | Supported | |
| Static assets | Supported | No range responses. See [static assets](/docs/static-assets) |
| WebSockets | Supported | Including through access policies |
| Access | Partial | Policies and groups attached to a worker. No standalone applications. See [access policies](/docs/tailscale#limit-who-can-reach-a-worker) |
| Cache API | Unavailable | No cache is configured, so don't use `caches` |
| Containers | Refused | |
| Workers AI, AI Search, Vectorize | Refused | Call an external service over HTTP |
| Hyperdrive | Refused | |
| Browser Rendering, Images, Stream | Refused | |
| Analytics Engine, Pipelines | Refused | |
| Email sending | Refused | |
| Rate limiting binding | Refused | Use a Durable Object |
| Secrets Store | Refused | Use a worker secret. See [secrets](/docs/secrets) |
| mTLS certificates, VPC services | Refused | |
| Workers for Platforms | Refused | |
| DNS, zones, tunnels and other account resources | Not provided | Manage these in a separate stack with Alchemy's Cloudflare providers |

Every binding type outside the supported set is refused by name, so a new Cloudflare product fails clearly instead of being skipped.

## Worker settings

| Setting | Result | Notes |
| --- | --- | --- |
| `main`, `build` | Supported | Output must reduce to one module plus WebAssembly |
| `compatibility` | Supported | Date and flags are passed to workerd |
| `env` | Supported | Text, JSON, secrets and supported bindings |
| `crons` | Supported | |
| `assets` | Supported | `serveDirectly` is refused |
| `name` | Supported | Can't be changed after the first deploy |
| `workersDev` | Partial | Controls the worker's [Tailscale](/docs/tailscale) service. Preview URLs are refused |
| `domain` | Partial | Needs a [public endpoint](/docs/public-hostnames). Zone settings, redirects and previews are refused |
| `access` | Partial | See [access policies](/docs/tailscale#limit-who-can-reach-a-worker) |
| `source` | Partial | Astro, Foldkit and Effect UI. Other framework sources are refused |
| `logpush` | Ignored | Warns |
| `observability` | Ignored | Warns. See [observability](/docs/observability) |
| `cache` | Ignored | Warns |
| `limits` | Ignored | Warns. There is no CPU limit; set [memory](/docs/resources) instead |
| `placement` | Ignored | Warns. There is one host |
| `codeUpdateStrategy` | Ignored | Warns. See [deploys](/docs/deploys) |
| `routes` | Refused | Use `domain` |
| `script`, `rules`, `bundle: false` | Refused | |
| `version`, `preview` | Refused | No previews or gradual rollouts |
| `namespace` | Refused | |
| `tailConsumers`, `streamingTailConsumers` | Refused | |

Alchemy settings that only affect local development, such as `dev`, still work in `alchemy dev`.

## Storage settings

| Setting | Result | Notes |
| --- | --- | --- |
| D1 `migrations` | Supported | |
| D1 `importFiles`, `clone` | Refused | |
| D1 `readReplication`, `primaryLocationHint` | Ignored | **No warning** |
| R2 `domains`, `publicAccess`, `lifecycleRules`, `cors`, `localUploads` | Refused | |
| R2 `storageClass`, `locationHint`, `locks`, `forceDestroy` | Ignored | **No warning** |
| D1 or R2 `jurisdiction` | Refused | Unless it is the default |
| Durable Object `storage` choice | Ignored | Warns. Storage is always SQLite |

## Organism's own settings

Organism adds one optional key, `organism`, to a worker. Cloudflare's providers ignore it.

```ts
yield* Cloudflare.Worker("Api", {
  main: "./worker.ts",
  organism: {
    memoryMb: 256,
    tailscale: { tags: ["tag:internal"] },
  },
});
```

The accepted keys are `memoryMb`, `nodeEnv` and `tailscale.tags`. An unknown key is refused.

## Check your stack

Swap the providers and state store, then run a plan:

```sh
alchemy plan
```

Read the warnings as well as the errors. A clean plan means that Organism recognizes what you declared. It doesn't test how your code behaves without an edge cache, with one copy of each store, or after a restart. [Limitations](/docs/limitations) covers those questions.
