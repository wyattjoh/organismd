# Deploy to an Organism

A stack written for Cloudflare deploys to an Organism once you swap its providers and state. The website has the walkthrough: [deploy your first app](https://organismd.dev/docs/quick-start), [how deploys work](https://organismd.dev/docs/deploys) and [what is supported](https://organismd.dev/docs/compatibility). The [`organismd` skill](../skills/organismd/SKILL.md) holds the details.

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
    const worker = yield* Cloudflare.Worker("Api", {
      main: "./worker.ts",
      compatibility: { date: "2026-09-01" },
      // optional; only Organism reads it. `recordRequests: false` turns request counting off
      organism: { memoryMb: 256 },
    });
    return { url: worker.url };
  }),
);
```

Connect once per machine, then deploy:

```sh
organismctl token create --name laptop --admin   # on the host
bunx --bun alchemy profile edit --add Organism   # asks for the API URL and the token
bunx --bun alchemy deploy --stage prod
```

In CI, set `ORGANISM_URL` and `ORGANISM_API_TOKEN` instead, with a [deploy token](https://organismd.dev/docs/api-tokens) for that one stack.

## Good to know

- **Workers joined by service bindings are one App.** They share a process and data, and a deployed Worker can't move to another App.
- **The deploy history names your git commit** when you deploy from a clean checkout.
- **A Worker's `url`** is its public hostname, else its Tailscale address, else a loopback port on the host.
- **Removing an App's last Worker deletes the App and its data.** So does `alchemy destroy`.
- **Don't run `alchemy plan --detailed`** on a stack that declares `SecretKey` values: it can print them.

## Work on this repository's example

Run `bun install --cwd packages --frozen-lockfile`. From `packages/alchemy`, use the same commands with `bun ../node_modules/alchemy/bin/cli.js` in place of `bunx --bun alchemy`, and import the provider from `./src/index.ts`.

## Coming from `Organism.App`

Provider 0.5 removed it. Follow the [migration steps](../skills/organismd/references/migrating-organism-app.md) to keep the App's data.
