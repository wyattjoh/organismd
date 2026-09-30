import { afterAll, describe, expect, test } from "bun:test";
import { readFileSync } from "node:fs";
import path from "node:path";
import { appFor, expectSuccess, ingress, ORGANISM, object, stack, unique } from "./harness.ts";

// A deploy starts Nodes and waits for every one to serve the new Version;
// the cron needs up to a minute more to fire.
const DEPLOY_TIMEOUT = 240_000;

const fixture = (file: string) =>
  readFileSync(path.join(import.meta.dirname, "fixtures", file), "utf8");

/**
 * Polls `GET route` through Ingress until its body is `expected`, and
 * returns the last body seen.
 */
const eventually = async (host: string, route: string, expected: string, timeoutMs = 60_000) => {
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

describe("a Primary Worker that consumes its Queue and runs a cron", () => {
  const host = `${unique("queues")}.test`;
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
    "worker.ts": fixture("queue-worker.ts"),
  });
  afterAll(() => shop.dispose(), DEPLOY_TIMEOUT);

  test(
    "consumes a produced message and fires the cron",
    async () => {
      expectSuccess("alchemy deploy", await shop.deploy());
      expect(await appFor(host)).toBeDefined();

      expect((await ingress(host, "/send?id=first")).body).toBe("sent");
      expect(await eventually(host, "/job?id=first", "consumed first")).toBe("consumed first");

      // celld fires a `* * * * *` cron at the top of each minute.
      expect(await eventually(host, "/cron", "fired * * * * *", 120_000)).toBe("fired * * * * *");
    },
    DEPLOY_TIMEOUT,
  );
});

/**
 * A stack whose Primary Worker consumes `Jobs` and a dead-letter queue
 * `Dlq` through explicit Consumer resources. The Worker never names `Dlq`,
 * so only the Consumers depend on it. `dlqProps` are `Dlq`'s props, and
 * `dlqConsumer` leaves its Consumer out when `false`.
 */
const consumersSource = (host: string, dlqProps: string, dlqConsumer = true) => `
import * as Alchemy from "alchemy";
import * as Cloudflare from "alchemy/Cloudflare";
import * as Effect from "effect/Effect";
import * as Organism from ${JSON.stringify(ORGANISM)};
import Api, { Jobs } from "./worker.ts";

export default Alchemy.Stack(
  "OrganismTest",
  { providers: Organism.providers(), state: Alchemy.localState() },
  Effect.gen(function* () {
    const worker = yield* Api;
    const jobs = yield* Jobs;
    const dlq = yield* Cloudflare.Queues.Queue("Dlq", ${dlqProps});
    yield* Cloudflare.Queues.Consumer("JobsConsumer", {
      queueId: jobs.queueId,
      scriptName: worker.workerName,
      deadLetterQueue: dlq.queueName,
      settings: { maxRetries: 0, maxWaitTimeMs: 1000 },
    });
    ${
      dlqConsumer
        ? `yield* Cloudflare.Queues.Consumer("DlqConsumer", {
      queueId: dlq.queueId,
      scriptName: worker.workerName,
      settings: { maxWaitTimeMs: 1000 },
    });`
        : ""
    }
    const app = yield* Organism.App("Shop", { worker, hosts: [${JSON.stringify(host)}] });
    return { app: app.name, dlq: dlq.queueName };
  }),
);
`;

describe("explicit Queue Consumers of a Primary Worker", () => {
  const host = `${unique("consumers")}.test`;
  const pinned = unique("dlq");
  const shop = stack({
    "alchemy.run.ts": consumersSource(host, "{}"),
    "worker.ts": fixture("consumer-worker.ts"),
  });
  afterAll(() => shop.dispose(), DEPLOY_TIMEOUT);

  /**
   * The consumer attachment celld keeps for `queue` in the App's Prefix.
   */
  const attachment = async (queue: string) => {
    const app = await appFor(host);
    return object(`${app!.name}/deploy/queues/${queue}/consumer.json`);
  };

  test(
    "consume a produced message and dead-letter into a Queue created alongside the Worker",
    async () => {
      expectSuccess("alchemy deploy", await shop.deploy());
      expect((await ingress(host, "/send?id=first")).body).toBe("sent");
      expect(await eventually(host, "/job?id=first", "consumed first")).toBe("consumed first");

      expect((await ingress(host, "/send?id=fail-first")).body).toBe("sent");
      expect(await waitForDead(host, "fail-first")).toStartWith("dead fail-first from ");
    },
    DEPLOY_TIMEOUT,
  );

  test(
    "follow a replaced dead-letter Queue to its new name",
    async () => {
      shop.write("alchemy.run.ts", consumersSource(host, `{ name: ${JSON.stringify(pinned)} }`));
      expectSuccess("alchemy deploy", await shop.deploy());
      expect((await ingress(host, "/send?id=fail-second")).body).toBe("sent");
      expect(await waitForDead(host, "fail-second")).toBe(`dead fail-second from ${pinned}`);
      expect((await attachment(pinned))?.consumer).toBeTruthy();
    },
    DEPLOY_TIMEOUT,
  );

  test(
    "detach a Consumer removed from the stack",
    async () => {
      shop.write(
        "alchemy.run.ts",
        consumersSource(host, `{ name: ${JSON.stringify(pinned)} }`, false),
      );
      expectSuccess("alchemy deploy", await shop.deploy());
      // celld keeps the attachment and leaves out its consumer.
      const detached = await attachment(pinned);
      expect(detached?.queue).toBe(pinned);
      expect(detached?.consumer ?? null).toBeNull();
      // The Consumer that stays is still attached.
      expect((await ingress(host, "/send?id=third")).body).toBe("sent");
      expect(await eventually(host, "/job?id=third", "consumed third")).toBe("consumed third");
    },
    DEPLOY_TIMEOUT,
  );
});

/**
 * Polls `/dead?id=` until the dead-letter consumer recorded `id`, and
 * returns what it recorded.
 */
const waitForDead = async (host: string, id: string) => {
  const deadline = Date.now() + 60_000;
  let body = "pending";
  while (Date.now() < deadline) {
    body = (await ingress(host, `/dead?id=${id}`)).body;
    if (body !== "pending") {
      break;
    }
    await Bun.sleep(1_000);
  }
  return body;
};
