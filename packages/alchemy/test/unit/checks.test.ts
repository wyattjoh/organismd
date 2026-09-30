import { describe, expect, test } from "bun:test";
import * as Output from "alchemy/Output";
import { Stack } from "alchemy/Stack";
import * as Effect from "effect/Effect";
import * as Exit from "effect/Exit";
import * as Redacted from "effect/Redacted";
import { refuseUnsupported } from "../../src/checks.ts";

type Declared = { Type: string; id: string; Props: Record<string, unknown> };

const resource = ({ Type, id, Props }: Declared) => ({ Type, FQN: id, LogicalId: id, Props });

// A value that waits on another resource's output, like `cache.namespaceId`
// for a KV namespace the plan creates.
const cache = resource({ Type: "Cloudflare.KV.Namespace", id: "Cache", Props: {} });
const pending = new Output.PropExpr(Output.of(cache as any), "namespaceId");

/**
 * The sweep's refusal for a stack of `declared` resources, or `undefined`.
 */
const sweep = async (declared: Declared[], bindings: Record<string, unknown[]> = {}) => {
  const resources = Object.fromEntries([cache, ...declared.map(resource)].map((r) => [r.FQN, r]));
  const exit = await Effect.runPromiseExit(
    refuseUnsupported().pipe(
      Effect.provideService(Stack, {
        name: "Test",
        stage: "unit",
        resources,
        bindings,
        actions: {},
        output: undefined,
      } as any),
    ),
  );
  return Exit.isSuccess(exit) ? undefined : String(Exit.isFailure(exit) && exit.cause);
};

const bucket = (Props: Record<string, unknown>): Declared => ({
  Type: "Cloudflare.R2.Bucket",
  id: "Files",
  Props,
});

const worker = (Props: Record<string, unknown>): Declared => ({
  Type: "Cloudflare.Worker",
  id: "Api",
  Props: { main: "./worker.ts", ...Props },
});

describe("refuseUnsupported", () => {
  test("allows expression-backed props that resolve to allowed values", async () => {
    expect(
      await sweep([
        worker({ routes: Output.literal([]), env: Output.literal({}), tags: [pending] }),
        bucket({
          name: pending,
          jurisdiction: Output.literal("default"),
          cors: Output.literal([]).pipe(Output.map((rules) => rules)),
        }),
      ]),
    ).toBeUndefined();
  });

  for (const [what, jurisdiction] of [
    ["a literal", Output.literal("eu")],
    [
      "an expression over a literal",
      Output.literal("EU").pipe(Output.map((j: string) => j.toLowerCase())),
    ],
    ["a raw Effect, which reaches the provider unevaluated", Effect.succeed("eu")],
  ] as const) {
    test(`refuses a jurisdiction from ${what} next to an unresolved name`, async () => {
      expect(await sweep([bucket({ name: pending, jurisdiction })])).toContain(
        "R2 bucket Files: jurisdiction",
      );
    });
  }

  test("refuses expression-backed unsupported Worker props", async () => {
    expect(await sweep([worker({ routes: Output.literal([{ pattern: "a/*" }]) })])).toContain(
      "Worker Api: `routes` is not supported",
    );
  });

  test("allows assets and refuses routing celld doesn't take", async () => {
    expect(
      await sweep([
        worker({
          assets: {
            directory: "./public",
            notFoundHandling: "404-page",
            runWorkerFirst: ["/api/*", "!/api/docs"],
          },
        }),
        worker({ assets: pending }),
      ]),
    ).toBeUndefined();
    expect(
      await sweep([worker({ assets: { directory: "./public", serveDirectly: false } })]),
    ).toContain("Worker Api: `assets.serveDirectly` is not supported");
    for (const routes of [["api/*"], ["/a", "/a"], ["!/a"], []]) {
      expect(
        await sweep([worker({ assets: { directory: "./public", runWorkerFirst: routes } })]),
      ).toContain("Worker Api: `assets.runWorkerFirst`");
    }
  });

  test("allows env values of every kind and refuses organism's reserved names", async () => {
    expect(
      await sweep([
        worker({
          env: {
            GREETING: "hi",
            JOBS: pending,
            NAME: Output.literal("x"),
            TOKEN: Redacted.make("s"),
            LIMITS: Output.literal({ max: 1 }),
          },
        }),
      ]),
    ).toBeUndefined();
    expect(await sweep([worker({ env: { __ORGANISM_X: Output.literal("x") } })])).toContain(
      "Worker Api: env name __ORGANISM_X starts with __ORGANISM_",
    );
  });
});

describe("refuseUnsupported for service bindings and Queue Consumers", () => {
  const api = resource({ Type: "Cloudflare.Worker", id: "Api", Props: { main: "./api.ts" } });
  const helperOf = (Props: Record<string, unknown>): Declared => ({
    Type: "Cloudflare.Worker",
    id: "Helper",
    Props: { main: "./helper.ts", ...Props },
  });
  const helper = resource(helperOf({}));
  const jobs = resource({ Type: "Cloudflare.Queues.Queue", id: "Jobs", Props: {} });
  const nameOf = (worker: object) => new Output.PropExpr(Output.of(worker as any), "workerName");
  const app = (id: string, worker: object): Declared => ({
    Type: "Organism.App",
    id,
    Props: { worker, hosts: [`${id}.test`] },
  });
  const consumer = (id: string, Props: Record<string, unknown>): Declared => ({
    Type: "Cloudflare.Queues.Consumer",
    id,
    Props: { queueId: new Output.PropExpr(Output.of(jobs as any), "queueId"), ...Props },
  });

  test("refuses a service binding to another Worker", async () => {
    const binds = {
      Api: [
        {
          sid: "Helper",
          data: { bindings: [{ type: "service", name: "Helper", service: nameOf(helper) }] },
        },
      ],
    };
    expect(await sweep([worker({}), helperOf({}), app("Shop", api)], binds)).toContain(
      "Worker Api: service binding Helper reaches another Worker, but Co-hosted Workers are not supported on an Organism in v1",
    );
  });

  test("allows crons on a Primary Worker", async () => {
    expect(await sweep([worker({ crons: ["* * * * *"] }), app("Shop", api)])).toBeUndefined();
  });

  test("allows Consumers of a Primary Worker", async () => {
    expect(
      await sweep([worker({}), app("Shop", api), consumer("Jobs1", { scriptName: nameOf(api) })]),
    ).toBeUndefined();
    expect(
      await sweep([
        worker({ name: "shop" }),
        app("Shop", api),
        consumer("Jobs1", { scriptName: "shop" }),
      ]),
    ).toBeUndefined();
  });

  test("refuses Consumers that no Primary Worker runs", async () => {
    expect(await sweep([worker({}), consumer("Jobs1", { scriptName: "elsewhere" })])).toContain(
      "Queue Consumer Jobs1: `scriptName` must be the `workerName` of a Worker in this stack",
    );
    expect(
      await sweep([
        worker({}),
        helperOf({}),
        app("Shop", api),
        consumer("Jobs1", { scriptName: nameOf(helper) }),
      ]),
    ).toContain("Queue Consumer Jobs1: Worker Helper is no App's Primary Worker");
  });

  test("refuses two Consumers of one queue", async () => {
    expect(
      await sweep([
        worker({}),
        helperOf({}),
        app("Shop", api),
        app("Admin", helper),
        consumer("Jobs1", { scriptName: nameOf(api) }),
        consumer("Jobs2", { scriptName: nameOf(helper) }),
      ]),
    ).toContain("Queue Consumers Jobs1 and Jobs2 consume the same queue");
  });
});

describe("refuseUnsupported", () => {
  test("skips only the values that wait on another resource", async () => {
    expect(
      await sweep([worker({ main: pending, name: pending, domain: pending })]),
    ).toBeUndefined();
    expect(
      await sweep([worker({ tags: [pending] })], {
        Api: [{ sid: "Ai", data: { bindings: [{ type: "ai", name: "Ai" }] } }],
      }),
    ).toContain("binding Ai has type `ai`");
    expect(
      await sweep([worker({})], {
        Api: [
          {
            sid: "Files",
            data: {
              bindings: [
                { type: "r2_bucket", name: "Files", bucketName: pending, jurisdiction: pending },
              ],
            },
          },
        ],
      }),
    ).toBeUndefined();
  });
});
