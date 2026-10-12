// An App created through `Organism.App` moves to a Worker that is its own
// App: the stack drops the App, pins the Worker's `name` to the App's name,
// and deploys with `--adopt`, which takes the App over with its Prefix, its
// data and its Durable Objects.
import { afterAll, describe, expect, test } from "bun:test";
import {
  api,
  appFor,
  attributes,
  DEPLOY_TIMEOUT,
  expectSuccess,
  fetchApp,
  keys,
  ORGANISM,
  stack,
} from "./harness.ts";

/**
 * The source of an `alchemy.run.ts` whose Worker `Api` binds a KV namespace
 * and hosts a Durable Object: served by the App `Shop`, or, once `name`
 * pins it, deployed as its own App.
 */
const source = (name?: string) => `
import * as Alchemy from "alchemy";
import * as Cloudflare from "alchemy/Cloudflare";
import * as Effect from "effect/Effect";
import * as Organism from ${JSON.stringify(ORGANISM)};

export default Alchemy.Stack(
  "OrganismTest",
  { providers: Organism.providers(), state: Organism.state() },
  Effect.gen(function* () {
    const cache = yield* Cloudflare.KV.Namespace("Cache");
    const worker = yield* Cloudflare.Worker("Api", {
      main: "./worker.js",
      compatibility: { date: "2026-09-01" },
      env: { CACHE: cache, COUNTER: Cloudflare.DurableObject("Counter") },
      ${name === undefined ? "" : `name: ${JSON.stringify(name)},`}
    });
    ${
      name === undefined
        ? `const app = yield* Organism.App("Shop", { worker });
    return { url: app.url };`
        : "return { url: worker.url };"
    }
  }),
);
`;

const worker = `
import { DurableObject } from "cloudflare:workers";

export class Counter extends DurableObject {
  async increment() {
    const count = ((await this.ctx.storage.get("count")) ?? 0) + 1;
    await this.ctx.storage.put("count", count);
    return count;
  }
}

export default {
  async fetch(request, env) {
    switch (new URL(request.url).pathname) {
      case "/put":
        await env.CACHE.put("greeting", "kept");
        return new Response("put");
      case "/get":
        return new Response((await env.CACHE.get("greeting")) ?? "missing");
      case "/count": {
        const counter = env.COUNTER.get(env.COUNTER.idFromName("shared"));
        return new Response(\`count \${await counter.increment()}\`);
      }
    }
    return new Response("not found", { status: 404 });
  },
};
`;

describe("an App created through Organism.App", () => {
  const shop = stack({ "alchemy.run.ts": source(), "worker.js": worker });
  afterAll(() => shop.dispose(), DEPLOY_TIMEOUT);

  let name = "";
  let owner = "";
  let prefix: string[] = [];

  test(
    "deploys with KV data and a Durable Object",
    async () => {
      expectSuccess("alchemy deploy", await shop.deploy());
      const app = await appFor(shop.stage);
      expect(app).toBeDefined();
      name = app!.name;
      owner = app!.owner!;
      expect(await fetchApp(name, "/put")).toEqual({ status: 200, body: "put" });
      expect(await fetchApp(name, "/count")).toEqual({ status: 200, body: "count 1" });
      prefix = await keys(name);
      expect(prefix).not.toBeEmpty();
    },
    DEPLOY_TIMEOUT,
  );

  test(
    "is not taken over by a Worker pinned to its name without --adopt",
    async () => {
      shop.write("alchemy.run.ts", source(name));
      const run = await shop.deploy();
      expect(run.exitCode).not.toBe(0);
      expect(run.output).toContain(`App ${name}`);
      expect(run.output).toContain("--adopt");
      const view = (await api("GET", `/apps/${name}`)).body;
      expect(view.owner).toBe(owner);
      expect(await fetchApp(name, "/get")).toEqual({ status: 200, body: "kept" });
    },
    DEPLOY_TIMEOUT,
  );

  test(
    "moves to that Worker with --adopt, keeping its Prefix, data and Durable Objects",
    async () => {
      expectSuccess("alchemy deploy --adopt", await shop.deploy(undefined, "--adopt"));
      const view = (await api("GET", `/apps/${name}`)).body;
      expect(view.owner).toStartWith(`alchemy:OrganismTest/${shop.stage}/Api/`);
      expect(view.previousOwner).toBe(owner);
      expect((await attributes(shop.stage, "Api")).organism.app).toBe(name);
      expect(await fetchApp(name, "/get")).toEqual({ status: 200, body: "kept" });
      expect(await fetchApp(name, "/count")).toEqual({ status: 200, body: "count 2" });
      expect(await keys(name)).toEqual(expect.arrayContaining(prefix));

      const plan = await shop.plan();
      expectSuccess("alchemy plan", plan);
      expect(plan.output).toContain("Plan: no changes");
    },
    DEPLOY_TIMEOUT,
  );

  test(
    "is deleted with its Prefix when the Worker is destroyed",
    async () => {
      expectSuccess("alchemy destroy", await shop.destroy());
      expect((await api("GET", `/apps/${name}`)).status).toBe(404);
      expect(await keys(name)).toBeEmpty();
    },
    DEPLOY_TIMEOUT,
  );
});
