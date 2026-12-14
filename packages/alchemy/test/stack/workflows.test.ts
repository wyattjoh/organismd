import { afterAll, describe, expect, test } from "bun:test";
import {
  DEPLOY_TIMEOUT,
  api,
  appsFor,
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

// The pinned workerd keeps the dead owner's lease for up to 20 seconds
// (ADR 0023). Allow 10 more seconds for replacement startup, takeover and
// polling, measured once from the signal, not from the replacement's /ready.
const RECOVERY_MS = 30_000;
const PROBE_MS = 8_000;
const LOST_OWNER =
  "failed: Cause([Die(UnknownError: An error occurred in Effect.tryPromise (cause: Error: Network connection lost.))])";

const observeUntil = async <T>(
  label: string,
  deadline: number,
  probe: (signal: AbortSignal) => Promise<{ value: T; observation: string }>,
  ready: (value: T) => boolean,
): Promise<T> => {
  let last = "not yet observed";
  for (;;) {
    const remaining = Math.floor(deadline - performance.now());
    if (remaining <= 0) break;
    try {
      const result = await probe(AbortSignal.timeout(Math.min(PROBE_MS, remaining)));
      last = result.observation;
      if (performance.now() < deadline && ready(result.value)) return result.value;
    } catch (cause) {
      throw new Error(`${label}: probe failed; last observation: ${last}`, { cause });
    }
    await Bun.sleep(Math.max(0, Math.min(500, deadline - performance.now())));
  }
  throw new Error(`${label}: deadline expired; last observation: ${last}`);
};

const requestWorkflow = async (
  port: number,
  route: string,
  id: string,
  signal: AbortSignal,
  method = "GET",
) => {
  const response = await fetch(`http://127.0.0.1:${port}/${route}?id=${id}`, {
    method,
    signal,
    redirect: "error",
    headers: { connection: "close" },
  });
  if (!response.ok) throw new Error(`${route} for ${id} returned HTTP ${response.status}`);
  return response.text();
};

const workflowStatus = async (
  port: number,
  id: string,
  signal: AbortSignal,
  allowed: readonly string[],
  allowLostOwner = false,
) => {
  const body = await requestWorkflow(port, "status", id, signal);
  if (allowLostOwner && body === LOST_OWNER) {
    return { value: { status: "old owner unreachable" }, observation: "Network connection lost" };
  }
  if (body === LOST_OWNER) throw new Error(`Workflow ${id}: Network connection lost`);
  // Do not include the response body in errors: a completed instance carries the secret.
  let value;
  try {
    value = JSON.parse(body);
  } catch {
    throw new Error(`Workflow ${id}: expected a native status response`);
  }
  if (!allowed.includes(value?.status)) {
    throw new Error(`Workflow ${id}: unexpected status ${JSON.stringify(value?.status)}`);
  }
  return { value, observation: value.status };
};

const assertOwnedWorkerd = async (pid: number) => {
  const daemonPid = Number(process.env.ORGANISM_TEST_DAEMON_PID);
  expect(Number.isSafeInteger(pid) && pid > 1).toBe(true);
  expect(Number.isSafeInteger(daemonPid) && daemonPid > 1).toBe(true);
  const ps = Bun.spawn(["ps", "-o", "ppid=", "-o", "comm=", "-p", String(pid)], {
    signal: AbortSignal.timeout(PROBE_MS),
    stdout: "pipe",
  });
  const [code, output] = await Promise.all([ps.exited, ps.stdout.text()]);
  expect(code).toBe(0);
  const [, parent, command] = /^(\d+)\s+(.+)$/.exec(output.trim()) ?? [];
  expect(Number(parent)).toBe(daemonPid);
  expect(command?.split("/").at(-1)).toBe("workerd");
};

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

  for (const [signal, id] of [
    ["SIGKILL", "first"],
    ["SIGTERM", "graceful"],
  ] as const) {
    test(
      `recovers the original waiting Workflow after ${signal}`,
      async () => {
        expect(new URL(process.env.ORGANISM_URL ?? "http://invalid").hostname).toBe("127.0.0.1");
        expectSuccess("alchemy deploy", await shop.deploy({ ORGANISM_TEST_API_KEY: secret }));
        const apps = await appsFor(shop.stage);
        expect(apps).toHaveLength(1);
        const app = apps[0];
        const readApp = async (signal: AbortSignal) => {
          const { status, body } = await api("GET", `/apps/${app.name}`, undefined, {}, signal);
          expect(status).toBe(200);
          expect(body).toMatchObject({ name: app.name, owner: app.owner, deleting: false });
          expect(body.roll).toBeUndefined();
          expect(body.instances).toHaveLength(1);
          return body;
        };
        const before = await readApp(AbortSignal.timeout(PROBE_MS));
        const old = before.instances[0];
        const { version, artifact, port } = before;
        const { generation } = old;
        expect(typeof version === "string" && version.length > 0).toBe(true);
        expect(typeof artifact === "string" && artifact.length > 0).toBe(true);
        expect(Number.isSafeInteger(generation) && generation >= 0).toBe(true);
        expect(old).toMatchObject({
          publicPort: port,
          ready: true,
          running: true,
        });
        const accepted = { version, artifact, port };
        const readAccepted = async (signal: AbortSignal) => {
          const view = await readApp(signal);
          expect(view).toMatchObject(accepted);
          const node = view.instances[0];
          expect(node).toMatchObject({ generation, publicPort: port });
          return node;
        };
        const send = (route: string) =>
          requestWorkflow(port, route, id, AbortSignal.timeout(PROBE_MS), "POST");

        expect(await send("start")).toBe(id);
        await observeUntil(
          `Workflow ${id} marker`,
          performance.now() + 90_000,
          async (signal) => {
            const marker = await requestWorkflow(port, "marked", id, signal);
            return { value: marker, observation: marker };
          },
          (marker) => marker === "marked waiting",
        );
        // The marker follows the retry, secret and sleep steps, but precedes waitForEvent.
        await observeUntil(
          `Workflow ${id} before ${signal}`,
          performance.now() + 10_000,
          (probeSignal) => workflowStatus(port, id, probeSignal, ["running", "waiting"]),
          (value) => value.status === "waiting",
        );
        const current = await readAccepted(AbortSignal.timeout(PROBE_MS));
        expect(current).toMatchObject({ pid: old.pid, running: true, ready: true });
        await assertOwnedWorkerd(old.pid);
        const signaledAt = performance.now();
        process.kill(old.pid, signal);
        const deadline = signaledAt + RECOVERY_MS;

        const node = await observeUntil(
          `replacement after ${signal}`,
          deadline,
          async (probeSignal) => {
            const node = await readAccepted(probeSignal);
            return { value: node, observation: JSON.stringify(node) };
          },
          (node) => node.running && node.ready && node.pid !== old.pid,
        );
        await assertOwnedWorkerd(node.pid);
        const healthyMs = Math.round(performance.now() - signaledAt);

        let unreachable = 0;
        await observeUntil(
          `Workflow ${id} recovery after ${signal}`,
          deadline,
          async (probeSignal) => {
            // SIGTERM hands off ownership; its first read must see the wait.
            const result = await workflowStatus(
              port,
              id,
              probeSignal,
              ["waiting"],
              signal === "SIGKILL",
            );
            if (result.observation === "Network connection lost") unreachable++;
            return result;
          },
          (value) => value.status === "waiting",
        );
        const waitingMs = Math.round(performance.now() - signaledAt);
        expect(await requestWorkflow(port, "marked", id, AbortSignal.timeout(PROBE_MS))).toBe(
          "marked waiting",
        );
        expect(await readAccepted(AbortSignal.timeout(PROBE_MS))).toMatchObject({
          pid: node.pid,
          running: true,
          ready: true,
        });
        console.info(
          `${signal}: PID ${old.pid} -> ${node.pid}, generation ${node.generation}, Version ${version}, Artifact ${artifact}; healthy +${healthyMs}ms, Workflow ${id} waiting +${waitingMs}ms (${unreachable} unreachable reads)`,
        );

        // This is the first and only event write for this instance.
        expect(await send("event")).toBe("sent");
        const done = await observeUntil(
          `Workflow ${id} completion`,
          performance.now() + 90_000,
          (probeSignal) =>
            workflowStatus(port, id, probeSignal, ["waiting", "queued", "running", "complete"]),
          (value) => value.status === "complete",
        );
        const { secret: recoveredSecret, ...output } = done.output;
        expect(output).toEqual({ id, attempts: 2, approved: true });
        expect(recoveredSecret === secret).toBe(true);
      },
      DEPLOY_TIMEOUT,
    );
  }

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

describe("unsupported Workflow settings", () => {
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
