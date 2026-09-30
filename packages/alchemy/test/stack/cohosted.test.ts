import { afterAll, describe, expect, test } from "bun:test";
import { readFileSync } from "node:fs";
import path from "node:path";
import { appFor, expectSuccess, ingress, ORGANISM, stack, unique } from "./harness.ts";

// A deploy starts Nodes and waits for every one to serve the new Version;
// the cron needs up to a minute more to fire.
const DEPLOY_TIMEOUT = 240_000;

const fixture = (file: string) =>
  readFileSync(path.join(import.meta.dirname, "fixtures", file), "utf8");

const helperSource = (greeting: string) =>
  fixture("cohosted-helper.ts").replace("GREETING", greeting);

/**
 * Polls `GET route` through Ingress until its body is `expected`, and
 * returns the last body seen.
 */
const eventually = async (host: string, route: string, expected: string, timeoutMs: number) => {
  const deadline = Date.now() + timeoutMs;
  let body = "";
  while (Date.now() < deadline) {
    body = (await ingress(host, route)).body;
    if (body === expected) {
      break;
    }
    await Bun.sleep(1_000);
  }
  return body;
};

describe("an App with a Co-hosted Worker, a Queue Consumer and a cron", () => {
  const host = `${unique("cohosted")}.test`;
  const shop = stack({
    "alchemy.run.ts": `
import * as Alchemy from "alchemy";
import * as Effect from "effect/Effect";
import * as Organism from ${JSON.stringify(ORGANISM)};
import Api from "./worker.ts";

export default Alchemy.Stack(
  "OrganismTest",
  { providers: Organism.providers(), state: Alchemy.localState() },
  Effect.gen(function* () {
    yield* Organism.App("Shop", { worker: yield* Api, hosts: [${JSON.stringify(host)}] });
  }),
);
`,
    "worker.ts": fixture("cohosted-worker.ts"),
    "helper.ts": helperSource("hello"),
  });
  afterAll(() => shop.dispose(), DEPLOY_TIMEOUT);

  test(
    "calls the Co-hosted Worker, consumes produced messages, and fires the cron",
    async () => {
      expectSuccess("alchemy deploy", await shop.deploy());
      expect(await appFor(host)).toBeDefined();

      expect(await ingress(host, "/helper")).toEqual({ status: 200, body: "hello organism" });

      expect((await ingress(host, "/send?id=first")).body).toBe("sent");
      expect(await eventually(host, "/job?id=first", "consumed first", 60_000)).toBe(
        "consumed first",
      );

      // celld fires a `* * * * *` cron at the top of each minute.
      expect(await eventually(host, "/cron", "fired * * * * *", 120_000)).toBe("fired * * * * *");
    },
    DEPLOY_TIMEOUT,
  );

  test(
    "Commits a changed Co-hosted Worker though the Primary Worker is unchanged",
    async () => {
      shop.write("helper.ts", helperSource("howdy"));
      expectSuccess("alchemy deploy", await shop.deploy());
      expect(await ingress(host, "/helper")).toEqual({ status: 200, body: "howdy organism" });
      // The consumer stays attached across the Commit.
      expect((await ingress(host, "/send?id=second")).body).toBe("sent");
      expect(await eventually(host, "/job?id=second", "consumed second", 60_000)).toBe(
        "consumed second",
      );
    },
    DEPLOY_TIMEOUT,
  );
});
