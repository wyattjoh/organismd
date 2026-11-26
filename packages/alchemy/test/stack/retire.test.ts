import { afterAll, describe, expect, test } from "bun:test";
import {
  api,
  appFor,
  DEPLOY_TIMEOUT,
  expectSuccess,
  keys,
  serve,
  stack,
  stackSource,
} from "./harness.ts";

const RETIRED =
  "Organism: Worker Api retires Durable Object class Counter; its objects stay in the App's Prefix";
const READDED = "Organism: Worker Api hosts retired Durable Object class Counter again";

/**
 * A stack whose Worker binds `env`, a Durable Object binding or none.
 */
const source = (env: string) => stackSource({ workerProps: env === "" ? "" : `env: { ${env} },` });

const COUNTER = 'COUNTER: Cloudflare.DurableObject("Counter")';

/**
 * An ordinary Worker counting in its `Counter` Durable Object, exported as
 * `className` too.
 */
const counterWorker = (className = "Counter") => `
import { DurableObject } from "cloudflare:workers";

export class ${className} extends DurableObject {
  async fetch() {
    const next = ((await this.ctx.storage.get("count")) ?? 0) + 1;
    await this.ctx.storage.put("count", next);
    return new Response(\`count \${next}\`);
  }
}

export default {
  fetch(request, env) {
    return (env.COUNTER ?? env.TALLY).getByName("shared").fetch(request);
  },
};
`;

const plainWorker = `
export default {
  fetch() {
    return new Response("no counter");
  },
};
`;

describe("retiring a Durable Object class", () => {
  const shop = stack({ "alchemy.run.ts": source(COUNTER), "worker.ts": counterWorker() });
  afterAll(() => shop.dispose(), DEPLOY_TIMEOUT);

  let name = "";

  test(
    "deploys with a warning naming the class and keeps its objects",
    async () => {
      expectSuccess("alchemy deploy", await shop.deploy());
      name = (await appFor(shop.stage))!.name;
      expect(await serve(shop.stage, "/")).toEqual({ status: 200, body: "count 1" });
      expect(await serve(shop.stage, "/")).toEqual({ status: 200, body: "count 2" });
      const before = (await api("GET", `/apps/${name}`)).body.version;

      shop.write("alchemy.run.ts", source(""));
      shop.write("worker.ts", plainWorker);
      const plan = await shop.plan();
      expectSuccess("alchemy plan", plan);
      expect(plan.output).toContain(RETIRED);
      const deploy = await shop.deploy();
      expectSuccess("alchemy deploy", deploy);
      expect(deploy.output).toContain(RETIRED);
      expect((await api("GET", `/apps/${name}`)).body.version).not.toBe(before);
      expect(await serve(shop.stage, "/")).toEqual({ status: 200, body: "no counter" });
      // The retired class's objects stay in the App's Prefix.
      expect(await keys(name)).not.toBeEmpty();
    },
    DEPLOY_TIMEOUT,
  );

  test(
    "serves the same objects again once the class is re-added",
    async () => {
      shop.write("alchemy.run.ts", source(COUNTER));
      shop.write("worker.ts", counterWorker());
      const deploy = await shop.deploy();
      expectSuccess("alchemy deploy", deploy);
      expect(deploy.output).toContain(READDED);
      expect(await serve(shop.stage, "/")).toEqual({ status: 200, body: "count 3" });
    },
    DEPLOY_TIMEOUT,
  );

  for (const [what, env] of [
    [
      "a new `className` under the same binding",
      'COUNTER: Cloudflare.DurableObject("Counter", { className: "Tally" })',
    ],
    ["`renamedFrom`", 'TALLY: Cloudflare.DurableObject("Tally", { renamedFrom: "Counter" })'],
  ] as const) {
    test(
      `refuses renaming the class with ${what} at plan time`,
      async () => {
        shop.write("alchemy.run.ts", source(env));
        shop.write("worker.ts", counterWorker("Tally"));
        try {
          const artifacts = await keys("_organism/artifacts");
          const before = (await api("GET", `/apps/${name}`)).body.version;
          const run = await shop.plan();
          expect(run.exitCode).not.toBe(0);
          expect(run.output).toContain(
            "Durable Object class Counter would be renamed to Tally, which an Organism does not support",
          );
          expect((await api("GET", `/apps/${name}`)).body.version).toBe(before);
          expect(await keys("_organism/artifacts")).toEqual(artifacts);
        } finally {
          shop.write("alchemy.run.ts", source(COUNTER));
          shop.write("worker.ts", counterWorker());
        }
      },
      DEPLOY_TIMEOUT,
    );
  }
});
