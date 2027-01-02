# Compatibility

Organism runs real workerd, so the language, web APIs and Node.js compatibility are those of Cloudflare's open source runtime. The tables below show which other products and settings work.

- **Supported**: works, with any difference noted.
- **Partial**: the main feature works, and some options don't.
- **Ignored**: the deploy continues without the setting.
- **Refused**: the plan or deploy fails and names the problem. Most refusals appear in `alchemy plan`, before anything changes.

## Products

| Product | Result | Notes |
| --- | --- | --- |
| [Workers](/docs/workers) | Supported | JavaScript, TypeScript and WebAssembly. Python is refused |
| Service bindings | Supported | Within one stack, including named entrypoints and RPC |
| Dynamic Worker loader | Supported | |
| [Durable Objects](/docs/durable-objects) | Partial | SQLite storage. No binding to a class in another worker |
| [Workflows](/docs/workflows) | Partial | No `limits`, `schedules` or `jurisdiction` |
| [KV](/docs/kv) | Supported | One copy, no edge cache |
| [D1](/docs/d1) | Partial | No replicas, clone or Time Travel. [Import](/docs/d1#move-a-database-from-cloudflare) with `organismctl` |
| [R2](/docs/r2) | Partial | No public URLs, lifecycle rules, CORS or events |
| [Queues](/docs/queues-and-cron) | Partial | One consumer for each queue. No delivery delay, pause or retention setting on the queue |
| [Cron triggers](/docs/queues-and-cron) | Supported | |
| [Static assets](/docs/static-assets) | Supported | No range responses |
| WebSockets | Supported | Including through access policies |
| [Access](/docs/tailscale#limit-who-can-reach-a-worker) | Partial | Policies and groups attached to a worker. No standalone applications |
| Cache API | Unavailable | Don't use `caches` |
| Workers AI, AI Search, Vectorize | Refused | Call an external service over HTTP |
| Rate limiting binding | Refused | Use a Durable Object |
| Secrets Store | Refused | Use a worker [secret](/docs/secrets) |
| DNS, zones, tunnels and other account resources | Not provided | Use a separate stack with Alchemy's Cloudflare providers |

Every other binding type is refused by name. That includes Containers, Hyperdrive, Browser Rendering, Images, Stream, Analytics Engine, Pipelines, email sending, mTLS certificates, VPC services and Workers for Platforms.

## Worker settings

| Setting | Result | Notes |
| --- | --- | --- |
| `main`, `build` | Supported | Output must reduce to one module plus WebAssembly |
| `compatibility`, `crons` | Supported | |
| `env` | Supported | Text, JSON, secrets and supported bindings |
| `assets` | Supported | `serveDirectly` is refused |
| `name` | Supported | Can't be changed after the first deploy |
| `workersDev` | Partial | Controls the worker's [Tailscale](/docs/tailscale) service. Preview URLs are refused |
| `domain` | Partial | Needs a [public endpoint](/docs/public-hostnames). Zone settings, redirects and previews are refused |
| `access` | Partial | See [access policies](/docs/tailscale#limit-who-can-reach-a-worker) |
| `source` | Partial | Astro, Foldkit and Effect UI only |
| `limits` | Ignored | Warns. There is no CPU limit; set [memory](/docs/resources) instead |
| `logpush`, `observability`, `cache`, `placement`, `codeUpdateStrategy` | Ignored | Warns |
| `routes` | Refused | Use `domain` |
| `version`, `preview` | Refused | No previews or gradual rollouts |
<!-- agents -->
| `script`, `rules`, `bundle: false`, `namespace`, `tailConsumers`, `streamingTailConsumers` | Refused | |
<!-- /agents -->

## Storage settings

| Setting | Result | Notes |
| --- | --- | --- |
| D1 `migrations` | Supported | |
| D1 `importFiles`, `clone` | Refused | [Import](/docs/d1#move-a-database-from-cloudflare) with `organismctl` instead |
| D1 `readReplication`, `primaryLocationHint` | Ignored | **No warning** |
| R2 `domains`, `publicAccess`, `lifecycleRules`, `cors`, `localUploads` | Refused | |
| R2 `storageClass`, `locationHint`, `locks`, `forceDestroy` | Ignored | **No warning** |
| D1 or R2 `jurisdiction` | Refused | Unless it is the default |
| Durable Object `storage` choice | Ignored | Warns. Storage is always SQLite |

## Moving Durable Objects

[`organismctl do`](/docs/cli#do) exports a class to a file and imports it into a class of an app on Organism. [`organismctl cloudflare export`](/docs/durable-objects#move-objects-from-cloudflare) exports a class from a Worker on Cloudflare. Only objects whose names you know can move from there, or into a class with another identity. There is no command to copy objects to Cloudflare.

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

The accepted keys are `memoryMb`, `nodeEnv`, [`outbound`](/docs/tailscale#call-your-tailnet), `protect`, `recordRequests`, `storageWarnAtMb`, `tailscale.tags` and [`tailscale.appTags`](/docs/tailscale#app-machines). An unknown key is refused. `recordRequests: false` stops [counting the app's requests](/docs/observability#request-metrics). `protect: true` [refuses to delete the app](/docs/cli#protect-an-app). `storageWarnAtMb` [warns about its storage use](/docs/cli#storage-warning).

## Check your stack

Swap the providers and state store, then run a plan and read the warnings as well as the errors:

```sh
alchemy plan
```

A clean plan means that Organism recognizes what you declared. It doesn't test how your code behaves without an edge cache, with one copy of each store, or after a restart. See [limitations](/docs/limitations).
