# Deploy to an Organism

A stack written for Cloudflare deploys to an Organism by swapping `Cloudflare.providers()` and `Cloudflare.state()` for `Organism.providers()` and `Organism.state()`, which keeps the stack's state in the Organism's bucket. Nothing else changes: the stack yields stock `Cloudflare.Worker` and `Cloudflare.Website.*` resources and returns their `url`. Each Worker is the deploy unit, as on Cloudflare: Workers joined by service bindings deploy together as one App, sharing its Instance, Prefix and data, named after its anchor Worker (the one no other Worker binds), and Committed atomically. This example assumes `alchemy.run.ts` and `worker.ts` are in `packages/alchemy/`, where the local provider and Alchemy dependencies are available (change the import path if you integrate the package into another project):

```ts
// alchemy.run.ts
import * as Alchemy from "alchemy";
import * as Cloudflare from "@alchemy.run/cloudflare";
import * as Effect from "effect/Effect";
import * as Organism from "./src/index.ts";

export default Alchemy.Stack(
  "Hello",
  { providers: Organism.providers(), state: Organism.state() },
  Effect.gen(function* () {
    const worker = yield* Cloudflare.Worker("Api", {
      main: "./worker.ts",
      compatibility: { date: "2026-09-01" },
      // Optional, organism-only, and ignored by Cloudflare's own providers.
      organism: { memoryMb: 256 },
    });
    return { url: worker.url, port: Organism.attributesOf(worker).port };
  }),
);
```

```ts
// worker.ts
export default {
  fetch() {
    return new Response("Hello from organismctl");
  },
};
```

With organismd running and its TCP API reachable, connect once. Create a token on the host, then add Organism to your Alchemy profile from the directory containing your `alchemy.run.ts`:

```sh
organismctl token create --name laptop --admin   # on the host
bunx --bun alchemy profile edit --add Organism   # asks for the API URL and the token
bunx --bun alchemy deploy --stage prod           # prints the stack's outputs
```

This uses the `default` profile. For another Organism, run `alchemy profile create work` and pass `--profile work` to `profile edit` and `deploy`. An admin token reaches every App; for CI, use a [deploy token](operating.md#api-tokens) scoped to one stack.

To deploy this repository's own example stack, run `bun install --cwd packages --frozen-lockfile`, then the same commands from `packages/alchemy`, with `bun ../node_modules/alchemy/bin/cli.js` in place of `bunx --bun alchemy`.

The prompts collect `url` (the TCP API URL) and `apiToken` (masked). For non-interactive setup, add `--method stored --set url=https://organism.example --set apiToken=env:DEPLOY_TOKEN` to the edit command, with `DEPLOY_TOKEN` already in the environment; avoid putting tokens directly on the command line. Alchemy owns profile storage and permissions, and `profile show` masks the token. `ALCHEMY_PROFILE=work` also selects the profile. A complete `ORGANISM_URL` / `ORGANISM_API_TOKEN` pair overrides it, including values from `--env-file`; a partial pair never mixes with stored credentials. In CI, set both environment variables: Alchemy does not use stored profiles there.

For the console, configure the profile from `packages/console`, set `ORGANISM_RUNTIME_TOKEN` to an observer token, then run `bun run deploy --profile work --stage dev --yes`. Its Worker receives the selected URL as a plain binding and the observer token, never the profile's, as an App secret, not in its Artifact. Set `ORGANISM_RUNTIME_URL` when Instances need a different API address (for example `http://127.0.0.1:3004` on the Organism's own host); it changes only the Worker's binding, not the deployment profile's URL. Without it, the profile URL must be reachable from **both** the deploy machine and the Organism's Instances. Profiles do not open SSH tunnels or retrieve remote credential files; exposing the API safely (for example on a private network) remains the operator's responsibility.

A Worker's `url` is its public hostname when it has a `domain` (see [Serve Apps publicly](networking.md#serve-apps-publicly)), else its Tailscale Service URL, else, for the App's anchor Worker only, `http://127.0.0.1:<port>`, its Instance's loopback port, as of the last deploy; a request there with a Host naming no Worker reaches the anchor, so the App's other Workers have no loopback `url`. Without Tailscale, put your own ingress in front of that port for other clients, and have it follow the port after each Roll (`GET /apps/{name}` reports the current one). `workersDev: false` keeps a Worker private, reachable only through service bindings, except that a routed App's anchor still serves the Hosts naming no Worker, and any of the App's services reaches it (ADR 0019). `Cloudflare.Worker.URL` (in `env`, or `VITE_PUBLIC_URL: Cloudflare.Worker.URL` for a Vite site) resolves before the build to the URL the Worker will be served at; it is refused for a Worker with no URL of its own. The optional `organism` key on a Worker's props sets App-wide settings (`memoryMb`, `nodeEnv`, the App's `env`, compatibility metadata stored with the App, not a process environment), which any Worker of the App may set but two may not set differently, and the Worker's own `tailscale.tags`. `Organism.attributesOf(worker)` reads a deployed Worker's App, anchor flag, Version, port, service and public hostnames.

`Cloudflare.Website.Vite` (TanStack Start, React Router and Vite SPAs), `Cloudflare.Website.Foldkit`, `Cloudflare.Website.EffectUI`, `Cloudflare.Website.Astro` and `Cloudflare.Website.StaticSite` deploy too, built by Alchemy's own source providers and collapsed into the one module workerd runs; a site with no server output deploys as an asset-only Worker. Astro needs `@alchemy.run/frontend-frameworks` (the same version as `alchemy`) and `astro` 7, and its build sees only plain vars. Redacted values are never made available at build time, even with a public prefix. Other Website kinds are refused at plan time, naming the kind.

A deployed Worker never moves to another App, whose Prefix doesn't hold its data: a plan whose bindings would join two deployed Apps, or split one, is refused, naming the Workers and the binding. Removing a Worker from the stack detaches it from its App at the App's next Commit, and destroying the App's last Worker deletes the App. Destroy the stack with `bun ../node_modules/alchemy/bin/cli.js destroy --stage dev --yes`; destroying an App removes its Prefix and its data. The provider is not a Cloudflare API emulator: unsupported bindings and features are refused, often at plan time. See [the provider package](../packages/alchemy) and [ADR 0013](adr/0013-worker-is-the-deploy-unit.md) for the integration boundary.

Known limitations of the pinned stock workerd and Alchemy, tracked as follow-ups and run as expected failures in the stack tests (see [the provider package](../packages/alchemy/README.md#known-limitations)): workerd's Assets service answers a Range request with 200 and the full body, not 206 (INFRA-482); native Worker `console` output is not ingested into organismd's log (INFRA-483); and `alchemy plan --detailed` can display raw or JWK `SecretKey` props (INFRA-466), so avoid it for stacks that declare them.

### Migrating from `Organism.App`

`@wyattjoh/organism-alchemy` 0.5 removes `Organism.App`. Upgrade organismd first: it refuses the old App fields and Commit shape, but keeps serving every App created the old way, with its old Tailscale Services and public hostname, until that App's first new Commit. Then move each stack over, keeping its App's Prefix, data and Durable Objects:

1. Delete the `Organism.App` declaration, and return the Worker's own `url` (or read `Organism.attributesOf(worker)`) instead of the App's attributes.
2. Pin the old Primary Worker's `name` to the old App's name (`organismctl status` lists it), so it becomes the anchor of an App of that name. Leave its other Workers' names as they were; their script names were already their `workerName`s.
3. Move the App's props onto the Worker:

   | `Organism.App` prop | On the Worker |
   | --- | --- |
   | `name` | the anchor Worker's `name` |
   | `memoryMb` | `organism: { memoryMb }` |
   | `env` | `organism: { nodeEnv }` |
   | `tailscale: { tags }` | `organism: { tailscale: { tags } }`, on each Worker with a service |
   | `public: { hostname }` | `domain: hostname` (`public: {}` used `<app>.<first domain>`: name it explicitly) |
   | `workerServices` | implicit: every Worker with `workersDev` on (the default) has a service named after its script; set `workersDev: false` on the ones that had none |

4. Review `alchemy plan --adopt` first, confirming the existing App name, Prefix and actual primary script stay unchanged. Then run `alchemy deploy --adopt`. The anchor finds the App owned by the old `Organism.App` resource and takes it over. Without `--adopt` the plan fails, naming the App and the flag.

The old provider could record a generated primary `workerName` and namespace identifiers even though organismd actually deployed that primary under the App's name. Pinning it to that App name preserves its existing script and Durable Objects; it is not an ordinary rename. Provider releases 0.5.0 and 0.6.0 incorrectly refuse this case: use a release containing the legacy-primary compatibility fix before migrating such a stack. The fix permits the mismatch only when the same stack/stage's persisted Worker identity and exactly one legacy App row prove that its primary references that old Worker name and its recorded App name equals the new valid pin. Planning and reconcile both check the evidence. A cohost, wrong App, missing or ambiguous evidence, or an already-migrated Worker receives no exception. Stop on a refusal; do not delete or fabricate state to bypass it.

The same deploy drops the `Organism.App` row from the stack's state without touching its App: the package keeps a provider for such rows that never deletes an App, since the row goes because the package removed the resource, not because you chose to delete the App. If no Worker took the App over, the deploy warns, naming it; adopt it later, or delete it with `organismctl app delete <name>` once its data is no longer needed.

A Worker Service the old App named differently from its Worker's script name now goes by the script name.

Known gaps in 0.5 (see ADR 0013):

- A routed Worker with assets serves them first and ignores `runWorkerFirst`.
- A routed asset-only Worker ignores its bindings at runtime.
- The 5-minute wait for a root of a multi-root App that never arrives is untested.
- An interrupted destroy can leave an App behind.
- A Worker that doesn't Commit its App (a callee, or a root a deploy leaves unchanged) records the App's Version and port as of before that deploy's Commit; its `url` is current.
- Ordinary changes to a deployed Worker's pinned `name` are now refused in both planning and reconcile to avoid stranding Durable Object data. Only the proven legacy-primary alias correction described above is allowed.
