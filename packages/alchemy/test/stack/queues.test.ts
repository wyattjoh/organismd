import { afterAll, describe, expect, test } from "bun:test";
import {
  DEPLOY_TIMEOUT,
  api,
  appFor,
  attributes,
  expectSuccess,
  fixture,
  ORGANISM,
  pollUntil,
  serve,
  stack,
  unique,
} from "./harness.ts";

/**
 * Polls `GET route` on the App of `stage` until its body is `expected`, and
 * returns the last body seen.
 */
const eventually = (stage: string, route: string, expected: string, timeoutMs = 60_000) =>
  pollUntil(
    async () => (await serve(stage, route)).body,
    (body) => body === expected,
    { timeoutMs, intervalMs: 1_000 },
  );

describe("a Worker that consumes its Queue and runs a cron", () => {
  const shop = stack({
    "alchemy.run.ts": `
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
`,
    "worker.ts": fixture("queue-worker.ts"),
  });
  afterAll(() => shop.dispose(), DEPLOY_TIMEOUT);

  test(
    "consumes a produced message and fires the cron",
    async () => {
      expectSuccess("alchemy deploy", await shop.deploy());
      expect(await appFor(shop.stage)).toBeDefined();

      expect((await serve(shop.stage, "/send?id=first")).body).toBe("sent");
      expect(await eventually(shop.stage, "/job?id=first", "consumed first")).toBe(
        "consumed first",
      );

      // organismd fires a `* * * * *` cron at the top of each minute.
      expect(await eventually(shop.stage, "/cron", "fired * * * * *", 120_000)).toBe(
        "fired * * * * *",
      );
    },
    DEPLOY_TIMEOUT,
  );
});

/**
 * A stack whose Worker consumes `Jobs` and a dead-letter queue
 * `Dlq` through explicit Consumer resources. The Worker never names `Dlq`,
 * so only the Consumers depend on it. `dlqProps` are `Dlq`'s props, and
 * `dlqConsumer` leaves its Consumer out when `false`.
 */
const consumersSource = (dlqProps: string, dlqConsumer = true) => `
import * as Alchemy from "alchemy";
import * as Cloudflare from "@alchemy.run/cloudflare";
import * as Effect from "effect/Effect";
import * as Organism from ${JSON.stringify(ORGANISM)};
import Api, { Jobs } from "./worker.ts";

export default Alchemy.Stack(
  "OrganismTest",
  { providers: Organism.providers(), state: Organism.state() },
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
    return { app: Organism.attributesOf(worker).app, dlq: dlq.queueName };
  }),
);
`;

describe("explicit Queue Consumers of a Worker", () => {
  const pinned = unique("dlq");
  const shop = stack({
    "alchemy.run.ts": consumersSource("{}"),
    "worker.ts": fixture("consumer-worker.ts"),
  });
  afterAll(() => shop.dispose(), DEPLOY_TIMEOUT);

  /**
   * Consumer targets from the App's last acknowledged Worker Artifact.
   */
  const consumers = async () => {
    const worker = await attributes(shop.stage, "Api");
    const { status, body } = await api("GET", `/apps/${worker.organism.app}/workers`);
    expect(status).toBe(200);
    const accepted = body.workers.find((member: any) => member.script === worker.workerName);
    return accepted.config.queues.consumers.map(
      (consumer: { queue: string; dead_letter_queue?: string }) => [
        consumer.queue,
        consumer.dead_letter_queue,
      ],
    );
  };

  test(
    "consume a produced message and dead-letter into a Queue created alongside the Worker",
    async () => {
      expectSuccess("alchemy deploy", await shop.deploy());
      expect((await serve(shop.stage, "/send?id=first")).body).toBe("sent");
      expect(await eventually(shop.stage, "/job?id=first", "consumed first")).toBe(
        "consumed first",
      );

      expect((await serve(shop.stage, "/send?id=fail-first")).body).toBe("sent");
      expect(await waitForDead(shop.stage, "fail-first")).toStartWith("dead fail-first from ");
    },
    DEPLOY_TIMEOUT,
  );

  test(
    "follow a replaced dead-letter Queue to its new name",
    async () => {
      shop.write("alchemy.run.ts", consumersSource(`{ name: ${JSON.stringify(pinned)} }`));
      expectSuccess("alchemy deploy", await shop.deploy());
      expect((await serve(shop.stage, "/send?id=fail-second")).body).toBe("sent");
      expect(await waitForDead(shop.stage, "fail-second")).toBe(`dead fail-second from ${pinned}`);
      const { queueId: jobs } = await attributes(shop.stage, "Jobs");
      const attached = await consumers();
      expect(attached).toHaveLength(2);
      expect(attached).toContainEqual([jobs, pinned]);
      expect(attached).toContainEqual([pinned, undefined]);
    },
    DEPLOY_TIMEOUT,
  );

  test(
    "detach a Consumer removed from the stack",
    async () => {
      shop.write("alchemy.run.ts", consumersSource(`{ name: ${JSON.stringify(pinned)} }`, false));
      expectSuccess("alchemy deploy", await shop.deploy());
      const { queueId: jobs } = await attributes(shop.stage, "Jobs");
      expect(await consumers()).toEqual([[jobs, pinned]]);
      // The Consumer that stays still dispatches.
      expect((await serve(shop.stage, "/send?id=third")).body).toBe("sent");
      expect(await eventually(shop.stage, "/job?id=third", "consumed third")).toBe(
        "consumed third",
      );
    },
    DEPLOY_TIMEOUT,
  );
});

/**
 * A stack whose `Api` and `Billing` both bind `Jobs`, which `Billing` consumes.
 * They are one App only when `joined` binds `Billing` from `Api`.
 */
const twoWorkersSource = (joined: boolean) => `
import * as Alchemy from "alchemy";
import * as Cloudflare from "@alchemy.run/cloudflare";
import * as Effect from "effect/Effect";
import * as Organism from ${JSON.stringify(ORGANISM)};

export default Alchemy.Stack(
  "OrganismTest",
  { providers: Organism.providers(), state: Organism.state() },
  Effect.gen(function* () {
    const jobs = yield* Cloudflare.Queues.Queue("Jobs");
    const seen = yield* Cloudflare.KV.Namespace("Seen");
    const billing = yield* Cloudflare.Worker("Billing", {
      main: "./worker.ts",
      compatibility: { date: "2026-09-01" },
      env: { SEEN: seen },
    });
    yield* Cloudflare.Worker("Api", {
      main: "./worker.ts",
      compatibility: { date: "2026-09-01" },
      env: { JOBS: jobs, SEEN: seen${joined ? ", BILLING: billing" : ""} },
    });
    yield* Cloudflare.Queues.Consumer("JobsConsumer", {
      queueId: jobs.queueId,
      scriptName: billing.workerName,
      settings: { maxWaitTimeMs: 1000 },
    });
  }),
);
`;

describe("a Queue sent to by one Worker and consumed by another", () => {
  const shop = stack({
    "alchemy.run.ts": twoWorkersSource(false),
    "worker.ts": `
export default {
  async fetch(request, env) {
    const url = new URL(request.url);
    const id = url.searchParams.get("id") ?? "";
    if (url.pathname === "/send") {
      await env.JOBS.send({ id });
      return new Response("sent");
    }
    return new Response((await env.SEEN.get(id)) ?? "pending");
  },
  async queue(batch, env) {
    for (const message of batch.messages) {
      await env.SEEN.put(message.body.id, \`consumed \${message.body.id}\`);
      message.ack();
    }
  },
};
`,
  });
  afterAll(() => shop.dispose(), DEPLOY_TIMEOUT);

  test(
    "is refused across two Apps, and delivers once a service binding makes them one",
    async () => {
      const refusal =
        "Organism: Queue Consumer JobsConsumer: Worker Api sends to its queue, but it and the consuming Worker Billing are separate Apps";
      for (const run of [await shop.plan(), await shop.deploy()]) {
        expect(run.exitCode).not.toBe(0);
        expect(run.output).toContain(refusal);
      }
      expect(await appFor(shop.stage)).toBeUndefined();

      shop.write("alchemy.run.ts", twoWorkersSource(true));
      expectSuccess("alchemy deploy", await shop.deploy());
      expect((await serve(shop.stage, "/send?id=first")).body).toBe("sent");
      expect(await eventually(shop.stage, "/seen?id=first", "consumed first")).toBe(
        "consumed first",
      );
    },
    DEPLOY_TIMEOUT,
  );
});

/**
 * Polls `/dead?id=` until the dead-letter consumer recorded `id`, and
 * returns what it recorded.
 */
const waitForDead = (stage: string, id: string) =>
  pollUntil(
    async () => (await serve(stage, `/dead?id=${id}`)).body,
    (body) => body !== "pending",
    { timeoutMs: 60_000, intervalMs: 1_000 },
  );
