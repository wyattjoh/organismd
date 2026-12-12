import { describe, expect, spyOn, test } from "bun:test";
import * as Provider from "alchemy/Provider";
import { Stack } from "alchemy/Stack";
import { State } from "alchemy/State";
import * as ConfigProvider from "effect/ConfigProvider";
import * as Effect from "effect/Effect";
import { WorkerLive } from "../../src/worker.ts";
import fixture from "./fixtures/legacy-primary-state.json";

const worker = {
  ...fixture.worker,
  attr: { ...fixture.worker.attr, durableObjectNamespaces: {} },
};
const news = { main: "./worker.ts", name: "jmapd" };
const resource = { Type: "Cloudflare.Worker", FQN: "Api", LogicalId: "Api", Props: news };
const cases = [
  ["ordinary rename", [worker]],
  ["missing primary", [worker, { ...fixture.app, props: {} }]],
  ["wrong App", [worker, { ...fixture.app, attr: { name: "different" } }]],
  [
    "cohost",
    [
      worker,
      {
        ...fixture.app,
        props: {
          worker: { workerName: "another-primary" },
          cohosted: [worker.attr],
        },
      },
    ],
  ],
  ["ambiguous Apps", [worker, fixture.app, { ...fixture.app, fqn: "Other" }]],
] as const;

for (const phase of ["diff", "reconcile"] as const) {
  describe(`WorkerLive.${phase} legacy alias guard`, () => {
    for (const [label, rows] of cases) {
      test(`refuses ${label} before App requests or staging`, async () => {
        const calls: string[] = [];
        const fetchStatus = (...[input, init]: Parameters<typeof fetch>) => {
          const path = new URL(String(input)).pathname;
          calls.push(`${init?.method} ${path}`);
          if (path !== "/status") throw new Error(`unexpected request: ${path}`);
          return Promise.resolve(Response.json({ id: "test-organism", workerdCommitVersion: 1 }));
        };
        const fetchSpy = spyOn(globalThis, "fetch").mockImplementation(
          Object.assign(fetchStatus, { preconnect: fetch.preconnect }),
        );
        try {
          const run = Effect.gen(function* () {
            const provider = yield* Provider.Provider("Cloudflare.Worker");
            return yield* provider[phase]!({
              id: "Api",
              fqn: "Api",
              instanceId: worker.instanceId,
              olds: worker.props,
              news,
              output: worker.attr,
              bindings: [],
              oldBindings: [],
              newBindings: [],
            } as any);
          }).pipe(
            Effect.provide(WorkerLive()),
            Effect.provideService(
              ConfigProvider.ConfigProvider,
              ConfigProvider.fromUnknown({
                ORGANISM_URL: "http://127.0.0.1:1",
                ORGANISM_API_TOKEN: "synthetic-unused",
              }),
            ),
            Effect.provideService(Stack, {
              name: "Legacy",
              stage: "prod",
              resources: { Api: resource },
              bindings: {},
              actions: {},
              output: undefined,
            } as any),
            Effect.provideService(
              State,
              Effect.succeed({
                list: () => Effect.succeed(rows.map((row) => row.fqn)),
                get: ({ fqn }: { fqn: string }) =>
                  Effect.succeed(rows.find((row) => row.fqn === fqn)),
              } as any),
            ),
          );
          await expect(Effect.runPromise(run as Effect.Effect<unknown>)).rejects.toThrow(
            "pinned name",
          );
          expect(calls).toEqual(["GET /status"]);
        } finally {
          fetchSpy.mockRestore();
        }
      });
    }
  });
}
