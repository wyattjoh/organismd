import { describe, expect, test } from "bun:test";
import * as Output from "alchemy/Output";
import { Stack } from "alchemy/Stack";
import { State } from "alchemy/State";
import * as Effect from "effect/Effect";
import { consumersWithin } from "../../src/worker.ts";

const resource = (Type: string, id: string, Props: Record<string, unknown>) => ({
  Type,
  FQN: id,
  LogicalId: id,
  Props,
});

const api = resource("Cloudflare.Worker", "Api", { main: "./worker.ts" });
const jobs = resource("Cloudflare.Queues.Queue", "Jobs", {});
const consumer = resource("Cloudflare.Queues.Consumer", "JobsConsumer", {
  queueId: new Output.PropExpr(Output.of(jobs as any), "queueId"),
  scriptName: new Output.PropExpr(Output.of(api as any), "workerName"),
});

/**
 * Resolves the consumers of `Api` within `within`, against a state store
 * whose `get` answers with `get`.
 */
const resolve = (get: (request: { fqn: string }) => Effect.Effect<unknown>, within: string) =>
  Effect.runPromise(
    consumersWithin("Api", "shop", within as any).pipe(
      Effect.provideService(Stack, {
        name: "Test",
        stage: "unit",
        resources: Object.fromEntries([api, jobs, consumer].map((r) => [r.FQN, r])),
        bindings: {},
        actions: {},
        output: undefined,
      } as any),
      Effect.provideService(State, Effect.succeed({ get } as any)),
    ) as Effect.Effect<Record<string, unknown>[] | undefined>,
  );

describe("consumersWithin", () => {
  test("resolves a Consumer's Queue from its recorded state", async () => {
    const recorded = {
      status: "created",
      fqn: "Jobs",
      attr: { queueId: "jobs", queueName: "jobs" },
    };
    expect(await resolve(() => Effect.succeed(recorded), "5 seconds")).toEqual([{ queue: "jobs" }]);
  });

  test("gives up within its budget when a state read never completes", async () => {
    const started = Date.now();
    expect(await resolve(() => Effect.never, "200 millis")).toBeUndefined();
    expect(Date.now() - started).toBeLessThan(5_000);
  });

  test("gives up within its budget when the Queue is never recorded", async () => {
    const started = Date.now();
    expect(await resolve(() => Effect.succeed(undefined), "600 millis")).toBeUndefined();
    expect(Date.now() - started).toBeLessThan(5_000);
  });
});
