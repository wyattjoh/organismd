import { afterAll, describe, expect, test } from "bun:test";
import {
  countingProxy,
  DEPLOY_TIMEOUT,
  fixture,
  appFor,
  expectSuccess,
  keys,
  ORGANISM,
  type Run,
  serve,
  stack,
  stackSource,
  workerSource,
} from "./harness.ts";

const bindingsWorker = fixture("bindings-worker.ts");

/**
 * A stack deploying each Effect-native Worker module in `modules`, each its
 * own App.
 */
const appsSource = (modules: string[]) => `
import * as Alchemy from "alchemy";
import * as Effect from "effect/Effect";
import * as Organism from ${JSON.stringify(ORGANISM)};
${modules.map((module, index) => `import Worker${index} from ${JSON.stringify(module)};`).join("\n")}

export default Alchemy.Stack(
  "OrganismTest",
  { providers: Organism.providers(), state: Organism.state() },
  Effect.gen(function* () {
${modules.map((_, index) => `    yield* Worker${index};`).join("\n")}
  }),
);
`;

/**
 * Asserts that a plan of `stage` failed with `message` and wrote nothing:
 * no App was created and no Artifact was staged.
 */
const expectRefused = async (run: Run, message: string, stage: string, artifacts: string[]) => {
  expect(run.exitCode).not.toBe(0);
  expect(run.output).toContain(message);
  expect(await appFor(stage)).toBeUndefined();
  expect(await keys("_organism/artifacts")).toEqual(artifacts);
};

describe("a Worker using the stock data bindings", () => {
  const shop = stack({
    "alchemy.run.ts": appsSource(["./worker.ts"]),
    "worker.ts": bindingsWorker,
  });
  afterAll(() => shop.dispose(), DEPLOY_TIMEOUT);

  let name = "";

  test(
    "serves KV, D1, R2, a Queue send and a Durable Object",
    async () => {
      expectSuccess("alchemy deploy", await shop.deploy());
      const app = await appFor(shop.stage);
      expect(app).toBeDefined();
      name = app!.name;
      expect(await serve(shop.stage, "/kv")).toEqual({ status: 200, body: "hello from kv" });
      expect(await serve(shop.stage, "/d1")).toEqual({ status: 200, body: "visits 1" });
      expect(await serve(shop.stage, "/d1")).toEqual({ status: 200, body: "visits 2" });
      expect(await serve(shop.stage, "/r2")).toEqual({ status: 200, body: "hello from r2" });
      expect(await serve(shop.stage, "/queue")).toEqual({ status: 200, body: "sent" });
      expect(await serve(shop.stage, "/do")).toEqual({ status: 200, body: "count 1" });
      expect(await serve(shop.stage, "/do")).toEqual({ status: 200, body: "count 2" });
      // The data lives in the App's own Prefix.
      expect(await keys(name)).not.toBeEmpty();
    },
    DEPLOY_TIMEOUT,
  );
});

test(
  "serves a Durable Object class bound under a dotted name",
  async () => {
    // Domain names each versioned view's class and binding `<Model>.<View>`.
    const dotted = stack({
      "alchemy.run.ts": appsSource(["./worker.ts"]),
      "worker.ts": bindingsWorker.replace('  "Counter",\n', '  "Model.View",\n'),
    });
    try {
      expectSuccess("alchemy deploy", await dotted.deploy());
      expect(await serve(dotted.stage, "/do")).toEqual({ status: 200, body: "count 1" });
      expect(await serve(dotted.stage, "/do")).toEqual({ status: 200, body: "count 2" });
    } finally {
      await dotted.dispose();
    }
  },
  DEPLOY_TIMEOUT,
);

test(
  "delivers service props to a named entrypoint through a dotted binding",
  async () => {
    const app = stack({
      "alchemy.run.ts": stackSource({
        preamble: `const target = yield* Cloudflare.Worker("Target", {
          main: "./target.ts", compatibility: { date: "2026-09-01" },
        });`,
        statements: `for (const [sid, props] of [
          ["Target", { tenant: "synthetic", flags: [true, false] }],
          ["SameTarget", { flags: [true, false], tenant: "synthetic" }],
        ]) {
          yield* worker.bind(sid, { bindings: [{
            type: "service", name: "Model.Service", service: target.workerName,
            entrypoint: "Named", props,
          }] });
        }`,
      }),
      "target.ts": `import { WorkerEntrypoint } from "cloudflare:workers";
export class Named extends WorkerEntrypoint {
  fetch() { return Response.json(this.ctx.props); }
}
export default { fetch() { return new Response("wrong entrypoint"); } };`,
      "worker.ts": `export default { fetch(request, env) { return env["Model.Service"].fetch(request); } };`,
    });
    try {
      expectSuccess("alchemy deploy", await app.deploy());
      const result = await serve(app.stage, "/");
      expect(result.status).toBe(200);
      expect(JSON.parse(result.body)).toEqual({ tenant: "synthetic", flags: [true, false] });
    } finally {
      await app.dispose();
    }
  },
  DEPLOY_TIMEOUT,
);

test.each([false, true])(
  "refuses secret service props alongside a pending output before staging (inside a raw Effect: %s)",
  async (rawEffect) => {
    const canary = "fake-service-props-canary";
    const marker = `{ __redacted__: ${JSON.stringify(canary)} }`;
    const app = stack({
      "alchemy.run.ts": stackSource({
        preamble: `const target = yield* Cloudflare.Worker("Target", { main: "./worker.ts" });`,
        statements: `yield* worker.bind("Target", { bindings: [{
          type: "service", name: "Service", service: target.workerName,
          props: { pending: target.workerName, nested: [${rawEffect ? `Effect.succeed(${marker})` : marker}] },
        }] });`,
      }),
      "worker.ts": workerSource("service"),
    });
    const proxy = countingProxy();
    try {
      const artifacts = await keys("_organism/artifacts");
      const run = await app.deploy(proxy.env);
      expect(run.output.includes(canary)).toBe(false);
      expect(run.exitCode).not.toBe(0);
      expect(run.output.includes("JSON object without secrets")).toBe(true);
      expect(proxy.count((method, path) => method === "POST" && path === "/artifacts")).toBe(0);
      expect(await appFor(app.stage)).toBeUndefined();
      expect(await keys("_organism/artifacts")).toEqual(artifacts);
    } finally {
      proxy.stop();
      await app.dispose();
    }
  },
  DEPLOY_TIMEOUT,
);

test(
  "loads a Dynamic Worker through a Worker Loader binding",
  async () => {
    const loader = stack({
      "alchemy.run.ts": stackSource({
        workerProps: "env: { LOADER: Cloudflare.Workers.WorkerLoader() },",
      }),
      "worker.ts": fixture("loader-worker.ts"),
    });
    try {
      expectSuccess("alchemy deploy", await loader.deploy());
      expect(await serve(loader.stage, "/")).toEqual({ status: 200, body: "sum 5050" });
    } finally {
      await loader.dispose();
    }
  },
  DEPLOY_TIMEOUT,
);

test(
  "warns when one data resource is bound from more than one App",
  async () => {
    const secondWorker = bindingsWorker.replace('"Api"', '"AdminApi"');
    const shared = stack({
      "alchemy.run.ts": appsSource(["./worker.ts", "./admin.ts"]),
      "worker.ts": bindingsWorker,
      "admin.ts": secondWorker,
    });
    try {
      const run = await shared.plan();
      expectSuccess("alchemy plan", run);
      for (const resource of [
        "KV namespace Cache",
        "D1 database Db",
        "R2 bucket Files",
        "Queue Jobs",
      ]) {
        expect(run.output).toContain(`Organism: ${resource} is bound from more than one App`);
      }
    } finally {
      await shared.dispose();
    }
  },
  DEPLOY_TIMEOUT,
);

test(
  "plans props backed by expressions that resolve to allowed values",
  async () => {
    const allowed = stack({
      "alchemy.run.ts": stackSource({
        preamble: `yield* Cloudflare.R2.Bucket("Files", { jurisdiction: Output.literal("default"), cors: Output.literal([]) });`,
        // Not `env`: Alchemy spreads a Worker's `env` into a new object before
        // any provider sees it, so an expression there becomes a binding.
        workerProps: "routes: Output.literal([]),",
      }),
      "worker.ts": workerSource("allowed"),
    });
    try {
      expectSuccess("alchemy plan", await allowed.plan());
    } finally {
      await allowed.dispose();
    }
  },
  DEPLOY_TIMEOUT,
);

// Everything below fails `alchemy plan` for a new Worker before anything is
// written, naming the binding or class.
const cases: [string, string, string, { preamble?: string; workerProps?: string }?][] = [
  [
    "an unsupported binding type",
    `yield* worker.bind("Ai", { bindings: [{ type: "ai", name: "Ai" }] });`,
    "binding Ai has type `ai`, which an Organism does not support",
  ],
  [
    "an R2 jurisdiction",
    `yield* worker.bind("Files", { bindings: [{ type: "r2_bucket", name: "Files", bucketName: "files", jurisdiction: "eu" }] });`,
    'R2 binding Files sets jurisdiction "eu"',
  ],
  [
    "an R2 bucket in a jurisdiction",
    `yield* Cloudflare.R2.Bucket("Files", { jurisdiction: "eu" });`,
    'R2 bucket Files: jurisdiction "eu" is not supported',
  ],
  [
    "an R2 bucket with Local Uploads",
    `yield* Cloudflare.R2.Bucket("Files", { localUploads: true });`,
    "R2 bucket Files: `localUploads` is not supported by an Organism",
  ],
  [
    "a Queue with a delivery delay",
    `yield* Cloudflare.Queues.Queue("Jobs", { deliveryDelay: 30 });`,
    "Queue Jobs: `deliveryDelay` is not supported by an Organism",
  ],
  [
    "a Durable Object transfer",
    `yield* worker.bind("Counter", { bindings: [{ type: "durable_object_namespace", name: "Counter", className: "Counter", transferredFrom: "OldApi" }] });`,
    "Durable Object class Counter cannot verify a source in its existing App",
  ],
  [
    "a Container binding",
    `yield* worker.bind("Box", { containers: [{ className: "Box" }] });`,
    "Containers are not supported",
  ],
  [
    "an empty binding name",
    `yield* worker.bind("Cache", { bindings: [{ type: "kv_namespace", name: "", namespaceId: "cache" }] });`,
    'binding name "" must be nonempty and contain no NUL',
  ],
  [
    "an env name organism reserves",
    `yield* worker.bind("Extra", { env: { __ORGANISM_SECRETS_TOKEN: "mine" } });`,
    "env name __ORGANISM_SECRETS_TOKEN starts with __ORGANISM_",
  ],
  // Alchemy plans a new resource whose props wait on another resource's
  // output without calling its own provider at all, so these are caught by
  // the stack-wide checks the other resources' plans run.
  [
    "an R2 jurisdiction on a bucket whose name is another resource's output",
    `yield* Cloudflare.R2.Bucket("Files", { name: cache.namespaceId, jurisdiction: "eu" });`,
    'R2 bucket Files: jurisdiction "eu" is not supported',
    { preamble: `const cache = yield* Cloudflare.KV.Namespace("Cache");` },
  ],
  [
    "an unsupported binding on a Worker with a prop from another resource's output",
    `yield* worker.bind("Ai", { bindings: [{ type: "ai", name: "Ai" }] });`,
    "binding Ai has type `ai`, which an Organism does not support",
    {
      preamble: `const cache = yield* Cloudflare.KV.Namespace("Cache");`,
      workerProps: "tags: [cache.namespaceId],",
    },
  ],
  // A value that resolves on its own is checked even when the same
  // resource has another value waiting on an output.
  [
    "a jurisdiction from a literal Output on a bucket declared before the Worker, named by another resource's output",
    "",
    "R2 bucket Files: jurisdiction",
    {
      preamble: `const cache = yield* Cloudflare.KV.Namespace("Cache"); yield* Cloudflare.R2.Bucket("Files", { name: cache.namespaceId, jurisdiction: Output.literal("eu") });`,
    },
  ],
  [
    "a jurisdiction from a literal Output on a bucket declared after the Worker, named by another resource's output",
    `yield* Cloudflare.R2.Bucket("Files", { name: cache.namespaceId, jurisdiction: Output.literal("eu") });`,
    "R2 bucket Files: jurisdiction",
    { preamble: `const cache = yield* Cloudflare.KV.Namespace("Cache");` },
  ],
  [
    "a jurisdiction from a raw Effect on a bucket declared before the Worker, named by another resource's output",
    "",
    "R2 bucket Files: jurisdiction",
    {
      preamble: `const cache = yield* Cloudflare.KV.Namespace("Cache"); yield* Cloudflare.R2.Bucket("Files", { name: cache.namespaceId, jurisdiction: Effect.succeed("eu") });`,
    },
  ],
  [
    "a jurisdiction from a raw Effect on a bucket declared after the Worker, named by another resource's output",
    `yield* Cloudflare.R2.Bucket("Files", { name: cache.namespaceId, jurisdiction: Effect.succeed("eu") });`,
    "R2 bucket Files: jurisdiction",
    { preamble: `const cache = yield* Cloudflare.KV.Namespace("Cache");` },
  ],
];
for (const [what, statements, message, extra] of cases) {
  test(
    `refuses ${what} at plan time before writing anything`,
    async () => {
      const refused = stack({
        "alchemy.run.ts": stackSource({
          ...extra,
          statements,
        }),
        "worker.ts": workerSource("refused"),
      });
      try {
        const artifacts = await keys("_organism/artifacts");
        await expectRefused(await refused.plan(), message, refused.stage, artifacts);
      } finally {
        await refused.dispose();
      }
    },
    DEPLOY_TIMEOUT,
  );
}
