# Quick start

`@wyattjoh/organism-alchemy` deploys an Alchemy stack to your own Organism. You need Bun, and a host already running organismd. To set one up, [install it with the Nix flake](/docs/install).

## Install the package

```sh
bun add @wyattjoh/organism-alchemy
```

This also installs matching versions of Alchemy, its Cloudflare package and Effect. If your project already has Effect, check `bun why effect`. With two copies, your secrets may be unreadable.

## Write the stack

Only `providers` and `state` come from Organism.

```ts
// alchemy.run.ts
import * as Alchemy from "alchemy";
import * as Cloudflare from "@alchemy.run/cloudflare";
import * as Effect from "effect/Effect";
import * as Organism from "@wyattjoh/organism-alchemy";

export default Alchemy.Stack(
  "Hello",
  { providers: Organism.providers(), state: Organism.state() },
  Effect.gen(function* () {
    const api = yield* Cloudflare.Worker("Api", {
      main: "./worker.ts",
      compatibility: { date: "2026-09-01" },
      env: { CACHE: yield* Cloudflare.KV.Namespace("Cache") },
    });
    return { url: api.url };
  }),
);
```

```ts
// worker.ts
interface Env {
  CACHE: KVNamespace;
}

export default {
  async fetch(_request: Request, env: Env) {
    const visits = Number(await env.CACHE.get("visits")) + 1;
    await env.CACHE.put("visits", String(visits));
    return new Response(`Visit ${visits}`);
  },
};
```

## Connect

Create a token on the host. This one can manage every app, so keep it to machines you trust.

```sh
organismctl token create --name laptop --admin
```

Then, next to your `alchemy.run.ts`, save the token and the API address, such as `https://organism-api.your-tailnet.ts.net`, in your Alchemy profile. You do this once per machine.

```sh
bunx --bun alchemy profile edit --add Organism
```

More than one Organism? Run `alchemy profile create work`, then add `--profile work` to these commands.

In CI, set `ORGANISM_URL` and `ORGANISM_API_TOKEN` instead, with a [deploy token](/docs/api-tokens) made for one stack.

## Deploy

```sh
bunx --bun alchemy plan --stage prod
bunx --bun alchemy deploy --stage prod
```

Alchemy prints the worker's address: its Tailscale URL, or a local port on the host if you don't use Tailscale.

## Before you go further

- Workers joined by service bindings run as [one app](/docs/architecture). Once deployed, a worker can't move to another app.
- Removing an app's last worker deletes the app and all its data.
- The plan names most [unsupported features](/docs/compatibility), such as containers, before anything is deployed.

## Use a coding agent

With the Organism skills, your agent can set up a project and deploy it.

```sh
bunx skills add https://organismd.dev
```

Agents can read any page as Markdown by adding `.md` to its address, and find every page at `/llms.txt`.
