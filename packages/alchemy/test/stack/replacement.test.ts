// A Worker keeps its App, Prefix and data across a `renamedFrom` rename, as
// its script name comes from its state. The Worker provider never plans a
// Replacement, so an App is never replaced under a stack.
import { expect, test } from "bun:test";
import {
  DEPLOY_TIMEOUT,
  api,
  appFor,
  appsFor,
  expectSuccess,
  fetchApp,
  keys,
  ORGANISM,
  stack,
} from "./harness.ts";

/**
 * A Worker counting its requests in a Durable Object, whose namespace is
 * keyed by the Worker's script name, answering with `label`.
 */
const counterWorker = (label: string) => `
import { DurableObject } from "cloudflare:workers";

export class Counter extends DurableObject {
  async fetch() {
    const count = ((await this.ctx.storage.get("count")) ?? 0) + 1;
    await this.ctx.storage.put("count", count);
    return new Response(${JSON.stringify(label)} + " " + count);
  }
}

export default {
  fetch(request, env) {
    return env.COUNTER.get(env.COUNTER.idFromName("one")).fetch(request);
  },
};
`;

/**
 * A stack deploying `./worker.js` as the Worker `id`, with `pipe` applied to
 * its declaration.
 */
const shopSource = (id: string, pipe?: string) => `
import * as Alchemy from "alchemy";
import * as Cloudflare from "@alchemy.run/cloudflare";
import * as Effect from "effect/Effect";
import * as Organism from ${JSON.stringify(ORGANISM)};

export default Alchemy.Stack(
  "OrganismTest",
  { providers: Organism.providers(), state: Organism.state() },
  Effect.gen(function* () {
    yield* Cloudflare.Worker(${JSON.stringify(id)}, {
      main: "./worker.js",
      compatibility: { date: "2026-09-01" },
      env: { COUNTER: Cloudflare.DurableObject("Counter") },
    })${pipe ? `.pipe(${pipe})` : ""};
  }),
);
`;

test(
  "a renamedFrom rename keeps the App, its Prefix and its data",
  async () => {
    const shop = stack({
      "alchemy.run.ts": shopSource("Api"),
      "worker.js": counterWorker("count"),
    });
    try {
      expectSuccess("alchemy deploy", await shop.deploy());
      const original = (await appFor(shop.stage))!.name;
      expect(original).toStartWith("organismtest-api-");
      expect(await fetchApp(original)).toEqual({ status: 200, body: "count 1" });

      shop.write("alchemy.run.ts", shopSource("Store", `Alchemy.renamedFrom("Api")`));
      expectSuccess("alchemy deploy after the rename", await shop.deploy());
      expect((await appsFor(shop.stage)).map((app) => app.name)).toEqual([original]);
      expect(await fetchApp(original)).toEqual({ status: 200, body: "count 2" });

      // New code on the renamed Worker still Commits to the same App.
      shop.write("worker.js", counterWorker("counted"));
      expectSuccess("alchemy deploy with new code", await shop.deploy());
      expect((await appsFor(shop.stage)).map((app) => app.name)).toEqual([original]);
      expect(await fetchApp(original)).toEqual({ status: 200, body: "counted 3" });

      expectSuccess("alchemy destroy", await shop.destroy());
      expect((await api("GET", `/apps/${original}`)).status).toBe(404);
      expect(await keys(original)).toBeEmpty();
    } finally {
      await shop.dispose();
    }
  },
  DEPLOY_TIMEOUT,
);
