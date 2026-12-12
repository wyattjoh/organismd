import { afterAll, describe, expect, test } from "bun:test";
import {
  DEPLOY_TIMEOUT,
  api,
  appFor,
  expectSuccess,
  fixture,
  ORGANISM,
  pollUntil,
  serve,
  stack,
  stackSource,
  unique,
} from "./harness.ts";

/**
 * The status of instance `id`, polled until `done` accepts it.
 */
const statusOf = (stage: string, id: string, done: (status: any) => boolean) =>
  pollUntil(
    async () => {
      const { body } = await serve(stage, `/status?id=${id}`);
      try {
        return JSON.parse(body);
      } catch {
        return { status: body };
      }
    },
    done,
    { timeoutMs: 90_000, intervalMs: 1_000 },
  );

/**
 * The marker instance `id` sets right before it waits for its event, polled
 * until it is `expected`.
 */
const marked = (stage: string, id: string, expected: string) =>
  pollUntil(
    async () => (await serve(stage, `/marked?id=${id}`)).body,
    (body) => body === expected,
    { timeoutMs: 90_000, intervalMs: 1_000 },
  );

/**
 * An Effect-native stack hosting `Orders` from `./worker.ts`.
 */
const effectSource = `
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

describe("an Effect-native Worker hosting a Workflow", () => {
  const secret = `sk-live-${unique("workflow")}`;
  const shop = stack({
    "alchemy.run.ts": effectSource,
    "worker.ts": fixture("workflow-effect-worker.ts"),
  });
  afterAll(() => shop.dispose(), DEPLOY_TIMEOUT);

  test(
    "retries a step, reads a secret in one, sleeps, and waits for an event across a Node restart",
    async () => {
      expectSuccess("alchemy deploy", await shop.deploy({ ORGANISM_TEST_API_KEY: secret }));
      expect((await serve(shop.stage, "/start?id=first")).body).toBe("first");
      // Set by the step right before `waitForEvent`.
      expect(await marked(shop.stage, "first", "marked waiting")).toBe("marked waiting");

      // The Node dies while the instance waits; organismd restarts it.
      const app = await appFor(shop.stage);
      const before = (await api("GET", `/apps/${app!.name}`)).body.nodes[0];
      process.kill(before.pid, "SIGKILL");
      const after = await pollUntil(
        async () => (await api("GET", `/apps/${app!.name}`)).body.nodes[0],
        (node) => node?.healthy === true && node.pid !== before.pid,
        { timeoutMs: 120_000, intervalMs: 1_000 },
      );
      expect(after.pid).not.toBe(before.pid);

      expect((await serve(shop.stage, "/event?id=first")).body).toBe("sent");
      const done = await statusOf(shop.stage, "first", (s) => s.status === "complete");
      expect(done).toMatchObject({
        status: "complete",
        output: { id: "first", attempts: 2, secret, approved: true },
      });
    },
    DEPLOY_TIMEOUT,
  );

  test(
    "warns at plan time when a deploy removes the Workflow",
    async () => {
      shop.write(
        "worker.ts",
        `import * as Cloudflare from "@alchemy.run/cloudflare";
import * as Effect from "effect/Effect";
import * as HttpServerResponse from "effect/http/HttpServerResponse";

export default Cloudflare.Worker(
  "Api",
  { main: import.meta.url, compatibility: { date: "2026-09-01" } },
  Effect.succeed({ fetch: Effect.succeed(HttpServerResponse.text("no workflows")) }),
);
`,
      );
      const plan = await shop.plan();
      expectSuccess("alchemy plan", plan);
      expect(plan.output).toMatch(
        /Organism: Workflow Orders \(\S+\) is removed from Worker Api: its instances error on their next activation, and their data stays in the App's Prefix/,
      );
      expectSuccess("alchemy deploy", await shop.deploy());
      expect((await serve(shop.stage, "/")).body).toBe("no workflows");
    },
    DEPLOY_TIMEOUT,
  );
});

describe("an ordinary Worker exporting a WorkflowEntrypoint", () => {
  const shop = stack({
    "alchemy.run.ts": stackSource({
      preamble: `
        const marks = yield* Cloudflare.KV.Namespace("Marks");
        const flow = Cloudflare.Workflow("Flow", { className: "Flow" });
      `,
      workerProps: `env: { FLOW: flow, FLOW_ALIAS: flow, MARKS: marks },`,
    }),
    "worker.ts": fixture("workflow-worker.ts"),
  });
  afterAll(() => shop.dispose(), DEPLOY_TIMEOUT);

  test(
    "creates, reads, pauses, resumes, restarts, terminates and sends events to instances",
    async () => {
      expectSuccess("alchemy deploy", await shop.deploy());

      expect((await serve(shop.stage, "/start?id=kept")).body).toBe("kept");
      expect(await marked(shop.stage, "kept", "marked 1")).toBe("marked 1");
      expect((await serve(shop.stage, "/pause?id=kept")).body).toBe("paused");
      expect((await statusOf(shop.stage, "kept", (s) => s.status === "paused")).status).toBe(
        "paused",
      );
      expect((await serve(shop.stage, "/resume?id=kept")).body).toBe("resumed");
      expect((await serve(shop.stage, "/event?id=kept&word=world")).body).toBe("sent");
      // `slept` holds whether the sleep took its 2 seconds.
      expect(await statusOf(shop.stage, "kept", (s) => s.status === "complete")).toMatchObject({
        status: "complete",
        output: { greeting: "hello kept, world", slept: true },
      });
      expect(JSON.parse((await serve(shop.stage, "/alias?id=kept")).body)).toEqual({
        id: "kept",
        status: { status: "complete", output: { greeting: "hello kept, world", slept: true } },
      });
      expect(await marked(shop.stage, "kept", "marked 1")).toBe("marked 1");

      // A restart runs the instance again from its first step.
      expect((await serve(shop.stage, "/restart?id=kept")).body).toBe("restarted");
      expect(await marked(shop.stage, "kept", "marked 2")).toBe("marked 2");
      expect((await serve(shop.stage, "/event?id=kept&word=again")).body).toBe("sent");
      expect(await statusOf(shop.stage, "kept", (s) => s.status === "complete")).toMatchObject({
        status: "complete",
        output: { greeting: "hello kept, again", slept: true },
      });

      expect((await serve(shop.stage, "/start?id=dropped")).body).toBe("dropped");
      expect((await serve(shop.stage, "/terminate?id=dropped")).body).toBe("terminated");
      expect((await statusOf(shop.stage, "dropped", (s) => s.status === "terminated")).status).toBe(
        "terminated",
      );
    },
    DEPLOY_TIMEOUT,
  );
});

describe("a Workflow bound under a dotted name", () => {
  const shop = stack({
    "alchemy.run.ts": stackSource({
      workerProps: `env: {
        "Model.DomainBackfill": Cloudflare.Workflow("Model.DomainBackfill", {
          className: "Model.DomainBackfill",
        }),
      },`,
    }),
    "worker.ts": fixture("workflow-dotted-worker.ts"),
  });
  afterAll(() => shop.dispose(), DEPLOY_TIMEOUT);

  test(
    "runs an instance reached by its dotted name, hiding organism's reserved names",
    async () => {
      expectSuccess("alchemy deploy", await shop.deploy());
      const keys = JSON.parse((await serve(shop.stage, "/keys")).body);
      for (const seen of [keys.handler, keys.imported]) {
        expect(seen).toContain("Model.DomainBackfill");
        expect(seen.filter((key: string) => key.startsWith("__ORGANISM_"))).toEqual([]);
      }
      expect((await serve(shop.stage, "/start?id=dotted")).body).toBe("dotted");
      expect(await statusOf(shop.stage, "dotted", (s) => s.status === "complete")).toMatchObject({
        status: "complete",
        output: "filled v2",
      });
    },
    DEPLOY_TIMEOUT,
  );
});

describe("Workflow settings celld can't honor", () => {
  for (const [prop, value] of [
    ["limits", "{ steps: 10 }"],
    ["schedules", '["0 * * * *"]'],
    ["jurisdiction", '"eu"'],
  ]) {
    test(
      `fail the plan naming \`${prop}\``,
      async () => {
        const refused = stack({
          "alchemy.run.ts": stackSource({
            workerProps: `env: { FLOW: Cloudflare.Workflow("Flow", { className: "Flow", ${prop}: ${value} }) },`,
          }),
          "worker.ts": fixture("workflow-worker.ts"),
        });
        try {
          const plan = await refused.plan();
          expect(plan.exitCode).not.toBe(0);
          expect(plan.output).toContain(
            `Organism: Workflow Flow: \`${prop}\` is not supported by an Organism`,
          );
        } finally {
          refused.remove();
        }
      },
      DEPLOY_TIMEOUT,
    );
  }

  test(
    "fail the plan for a binding hosted by another Worker, pointing at RPC",
    async () => {
      const refused = stack({
        "alchemy.run.ts": stackSource({
          preamble: `const host = yield* Cloudflare.Worker("Host", {
      main: "./worker.ts",
      compatibility: { date: "2026-09-01" },
      env: { FLOW: Cloudflare.Workflow("Flow", { className: "Flow" }) },
    });`,
          workerProps: `env: {
        HOST: host,
        FLOW: Cloudflare.Workflow("Flow", { className: "Flow", scriptName: host.workerName }),
      },`,
        }),
        "worker.ts": fixture("workflow-worker.ts"),
      });
      try {
        const plan = await refused.plan();
        expect(plan.exitCode).not.toBe(0);
        expect(plan.output).toContain(
          "Workflow binding FLOW reaches Workflow class Flow on another Worker (Host)",
        );
        expect(plan.output).toContain("`bindWorker`");
      } finally {
        refused.remove();
      }
    },
    DEPLOY_TIMEOUT,
  );
});
