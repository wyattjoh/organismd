# Quick start

`@wyattjoh/organism-alchemy` deploys an Alchemy stack to your own Organism. You need Bun, and a host already running organismd.

## Install the package

```sh
bun add @wyattjoh/organism-alchemy
```

This also installs the versions of Alchemy, its Cloudflare package and Effect that it was built with, so you don't pick them yourself.

If your project already has Effect, check `bun why effect`. With two copies, your secrets may be unreadable.

## Write the stack

Resources come from Alchemy's Cloudflare package, as usual. Only `providers` and `state` come from Organism. This is `alchemy.run.ts`:

```ts
import * as Alchemy from "alchemy";
import * as Cloudflare from "@alchemy.run/cloudflare";
import * as Effect from "effect/Effect";
import * as Organism from "@wyattjoh/organism-alchemy";

export default Alchemy.Stack(
  "Hello",
  {
    providers: Organism.providers(),
    state: Organism.state(),
  },
  Effect.gen(function* () {
    const api = yield* Cloudflare.Worker("Api", {
      main: "./worker.ts",
      compatibility: { date: "2026-09-01" },
      env: {
        CACHE: yield* Cloudflare.KV.Namespace("Cache"),
      },
    });
    return { url: api.url };
  }),
);
```

And this is `worker.ts`:

```ts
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

Save your Organism's address and a token in your Alchemy profile. You do this once, and every stack you deploy from this machine uses it.

First, create a token on the host. This one can manage every app, so keep it to machines you trust.

```sh
organismctl token create --name laptop --admin
```

Then run this next to your `alchemy.run.ts`. It asks for the API address, such as `https://organism-api.your-tailnet.ts.net`, and the token.

```sh
bunx --bun alchemy profile edit --add Organism
```

More than one Organism? Run `alchemy profile create work`, then add `--profile work` to these commands.

CI doesn't use profiles. Set `ORGANISM_URL` and `ORGANISM_API_TOKEN` there, with a token made for one stack. If the app doesn't exist yet, add `--allow create`.

```sh
organismctl token create --name hello-ci --stack Hello --stage prod
```

## Deploy

Look over the plan, then deploy.

```sh
bunx --bun alchemy plan --stage prod
bunx --bun alchemy deploy --stage prod
```

Alchemy prints the worker's address: its Tailscale URL, or a local port on the host if you don't use Tailscale.

## Before you go further

- Workers joined by service bindings run as one app and share its data. Once deployed, a worker can't move to another app.
- Removing an app's last worker deletes the app and all its data.
- Containers are not supported yet. The plan names most unsupported features before anything is deployed.

## Use a coding agent

Install the Organism skills, and your agent can set up a project and deploy it. They are the same files as in the repository.

```sh
bunx skills add https://organismd.dev
```

Agents can also read any page as Markdown by adding `.md` to its address, and find everything at `/llms.txt`.
