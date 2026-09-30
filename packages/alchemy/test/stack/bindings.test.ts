import { afterAll, describe, expect, test } from "bun:test";
import { readFileSync } from "node:fs";
import path from "node:path";
import {
  api,
  appFor,
  expectSuccess,
  ingress,
  keys,
  ORGANISM,
  type Run,
  stack,
  stackSource,
  unique,
  workerSource,
} from "./harness.ts";

// A deploy starts Nodes and waits for every one to serve the new Version.
const DEPLOY_TIMEOUT = 240_000;

const bindingsWorker = readFileSync(
  path.join(import.meta.dirname, "fixtures/bindings-worker.ts"),
  "utf8",
);

/**
 * A stack deploying each Effect-native Worker module in `workers` as its own
 * App on the matching Host.
 */
const appsSource = (apps: { id: string; module: string; host: string }[]) => `
import * as Alchemy from "alchemy";
import * as Effect from "effect/Effect";
import * as Organism from ${JSON.stringify(ORGANISM)};
${apps.map((app, index) => `import Worker${index} from ${JSON.stringify(app.module)};`).join("\n")}

export default Alchemy.Stack(
  "OrganismTest",
  { providers: Organism.providers(), state: Organism.state() },
  Effect.gen(function* () {
${apps
  .map(
    (app, index) => `    yield* Organism.App(${JSON.stringify(app.id)}, {
      worker: yield* Worker${index},
      hosts: [${JSON.stringify(app.host)}],
    });`,
  )
  .join("\n")}
  }),
);
`;

/**
 * Asserts that a plan failed with `message` and wrote nothing: no App claims
 * `host` and no Artifact was staged.
 */
const expectRefused = async (run: Run, message: string, host: string, artifacts: string[]) => {
  expect(run.exitCode).not.toBe(0);
  expect(run.output).toContain(message);
  expect(await appFor(host)).toBeUndefined();
  expect(await keys("_organism/artifacts")).toEqual(artifacts);
};

describe("a Worker using the stock data bindings", () => {
  const host = `${unique("bound")}.test`;
  const shop = stack({
    "alchemy.run.ts": appsSource([{ id: "Shop", module: "./worker.ts", host }]),
    "worker.ts": bindingsWorker,
  });
  afterAll(() => shop.dispose(), DEPLOY_TIMEOUT);

  let name = "";

  test(
    "serves KV, D1, R2, a Queue send and a Durable Object through Ingress",
    async () => {
      expectSuccess("alchemy deploy", await shop.deploy());
      const app = await appFor(host);
      expect(app).toBeDefined();
      name = app!.name;
      expect(await ingress(host, "/kv")).toEqual({ status: 200, body: "hello from kv" });
      expect(await ingress(host, "/d1")).toEqual({ status: 200, body: "visits 1" });
      expect(await ingress(host, "/d1")).toEqual({ status: 200, body: "visits 2" });
      expect(await ingress(host, "/r2")).toEqual({ status: 200, body: "hello from r2" });
      expect(await ingress(host, "/queue")).toEqual({ status: 200, body: "sent" });
      expect(await ingress(host, "/do")).toEqual({ status: 200, body: "count 1" });
      expect(await ingress(host, "/do")).toEqual({ status: 200, body: "count 2" });
      // The data lives in the App's own Prefix.
      expect(await keys(name)).not.toBeEmpty();
    },
    DEPLOY_TIMEOUT,
  );

  for (const [what, worker, message] of [
    [
      "renaming",
      bindingsWorker.replaceAll("Counter", "Tally"),
      "Durable Object class Counter would be deleted or renamed",
    ],
    [
      "deleting",
      bindingsWorker
        .replace("const counters = yield* Counter;", "")
        .replace(/"\/do": Effect\.gen\(function\* \(\) \{[\s\S]*?\}\),\n/, ""),
      "Durable Object class Counter would be deleted or renamed",
    ],
  ] as const) {
    test(
      `refuses ${what} a Durable Object class at plan time`,
      async () => {
        shop.write("worker.ts", worker);
        try {
          const artifacts = await keys("_organism/artifacts");
          const before = (await api("GET", `/apps/${name}`)).body;
          const run = await shop.plan();
          expect(run.exitCode).not.toBe(0);
          expect(run.output).toContain(message);
          expect((await api("GET", `/apps/${name}`)).body.version).toBe(before.version);
          expect(await keys("_organism/artifacts")).toEqual(artifacts);
        } finally {
          shop.write("worker.ts", bindingsWorker);
        }
      },
      DEPLOY_TIMEOUT,
    );
  }
});

test(
  "warns when one data resource is bound from more than one App",
  async () => {
    const first = `${unique("first")}.test`;
    const second = `${unique("second")}.test`;
    const secondWorker = bindingsWorker.replace('"Api"', '"AdminApi"');
    const shared = stack({
      "alchemy.run.ts": appsSource([
        { id: "Shop", module: "./worker.ts", host: first },
        { id: "Admin", module: "./admin.ts", host: second },
      ]),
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
    const host = `${unique("expr")}.test`;
    const allowed = stack({
      "alchemy.run.ts": stackSource({
        preamble: `yield* Cloudflare.R2.Bucket("Files", { jurisdiction: Output.literal("default"), cors: Output.literal([]) });`,
        // Not `env`: Alchemy spreads a Worker's `env` into a new object before
        // any provider sees it, so an expression there becomes a binding.
        workerProps: "routes: Output.literal([]),",
        appProps: `hosts: [${JSON.stringify(host)}]`,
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
    "a service binding to another Worker of the stack",
    `yield* worker.bind("Helper", { bindings: [{ type: "service", name: "Helper", service: helper.workerName }] });`,
    "service binding Helper reaches another Worker, but Co-hosted Workers are not supported on an Organism in v1",
    {
      preamble: `const helper = yield* Cloudflare.Worker("Helper", { main: "./worker.ts", compatibility: { date: "2026-09-01" } });`,
    },
  ],
  [
    "a Durable Object transfer",
    `yield* worker.bind("Counter", { bindings: [{ type: "durable_object_namespace", name: "Counter", className: "Counter", transferredFrom: "OldApi" }] });`,
    "Durable Object class Counter is transferred from another Worker",
  ],
  [
    "a container on a class the Worker doesn't host",
    `yield* worker.bind("Box", { containers: [{ className: "Box" }] });`,
    "Container class Box is not a Durable Object class this Worker hosts",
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
      const host = `${unique("refused")}.test`;
      const refused = stack({
        "alchemy.run.ts": stackSource({
          ...extra,
          statements,
          appProps: `hosts: [${JSON.stringify(host)}]`,
        }),
        "worker.ts": workerSource("refused"),
      });
      try {
        const artifacts = await keys("_organism/artifacts");
        await expectRefused(await refused.plan(), message, host, artifacts);
      } finally {
        await refused.dispose();
      }
    },
    DEPLOY_TIMEOUT,
  );
}
