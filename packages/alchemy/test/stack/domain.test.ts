import { afterAll, describe, expect, test } from "bun:test";
import {
  DEPLOY_TIMEOUT,
  expectSuccess,
  fixture,
  ORGANISM,
  pollUntil,
  serve,
  stack,
} from "./harness.ts";

const BACKFILL =
  "Organism: Domain backfill Shop.DomainBackfillRun does not wait on an Organism: the views and projections it adds catch up on their first call, so plain reads right after this deploy may miss history; `atLeast` reads wait for it";

/**
 * A stack deploying the Domain model in `./worker.ts` with only its providers
 * and state swapped for an Organism's.
 */
const source = `
import * as Alchemy from "alchemy";
import * as Effect from "effect/Effect";
import * as Organism from ${JSON.stringify(ORGANISM)};
import Api from "./worker.ts";

export default Alchemy.Stack(
  "OrganismTest",
  { providers: Organism.providers(), state: Organism.state() },
  Effect.gen(function* () {
    yield* Api;
  }),
);
`;

/**
 * The model's Worker with its view at `version`.
 */
const worker = (version: number) =>
  fixture("domain-worker.ts").replace("const VERSION = 1;", `const VERSION = ${version};`);

/**
 * The view's total, read once the view has applied `receipt`. The first
 * calls after a deploy can reach the Node before it serves the new Version,
 * so it is polled until the view answers at `version`.
 */
const totalAfter = (stage: string, receipt: { stream: string; version: number }, version: number) =>
  pollUntil(
    async () => {
      const { status, body } = await serve(
        stage,
        `/total?stream=${encodeURIComponent(receipt.stream)}&version=${receipt.version}`,
      );
      return status === 200 ? JSON.parse(body) : { status, body };
    },
    (total) => total.version === version,
    { timeoutMs: 120_000, intervalMs: 1_000 },
  );

describe("a Domain model on Durable Objects", () => {
  const shop = stack({ "alchemy.run.ts": source, "worker.ts": worker(1) });
  afterAll(() => shop.dispose(), DEPLOY_TIMEOUT);

  let receipt = { stream: "", version: 0 };

  test(
    "deploys its dotted classes and backfill Workflow, warning that the backfill doesn't wait",
    async () => {
      // A first plan can't read the backfill, whose props wait on its Worker.
      const deploy = await shop.deploy();
      expectSuccess("alchemy deploy", deploy);
      expect(deploy.output).toContain(BACKFILL);
      for (let added = 0; added < 3; added++) {
        const { status, body } = await serve(shop.stage, "/add");
        expect(status).toBe(200);
        receipt = JSON.parse(body);
      }
      expect(receipt.stream).toBe("Counter/a");
      expect(await totalAfter(shop.stage, receipt, 1)).toEqual({ version: 1, sum: 3 });
    },
    DEPLOY_TIMEOUT,
  );

  test(
    "rebuilds a bumped view in its model's one class and reads it caught up",
    async () => {
      shop.write("worker.ts", worker(2));
      const plan = await shop.plan();
      expectSuccess("alchemy plan", plan);
      expect(plan.output).toContain(BACKFILL);
      // Domain hosts a model in one class (`Shop.Domain`) since beta.88, so a
      // view's new generation is a route there, not a class to retire.
      expect(plan.output).not.toContain("retires Durable Object class");
      expectSuccess("alchemy deploy", await shop.deploy());
      // Every event recorded before the bump, applied by the new generation.
      expect(await totalAfter(shop.stage, receipt, 2)).toEqual({ version: 2, sum: 6 });
    },
    DEPLOY_TIMEOUT,
  );
});
