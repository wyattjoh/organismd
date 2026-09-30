import { afterAll, describe, expect, test } from "bun:test";
import {
  api,
  appFor,
  expectSuccess,
  ingress,
  keys,
  stack,
  stackSource,
  unique,
  workerSource,
} from "./harness.ts";

// A deploy starts Nodes and waits for every one to serve the new Version.
const DEPLOY_TIMEOUT = 240_000;

describe("a plain Worker deployed as an App", () => {
  const host = `${unique("shop")}.test`;
  const shop = stack({
    "alchemy.run.ts": stackSource({ appProps: `hosts: [${JSON.stringify(host)}]` }),
    "worker.ts": workerSource("hello v1"),
  });
  afterAll(() => shop.dispose(), DEPLOY_TIMEOUT);

  let name = "";
  let version: string | null = null;

  test(
    "serves the Worker through Ingress on its Host",
    async () => {
      expectSuccess("alchemy deploy", await shop.deploy());
      const app = await appFor(host);
      expect(app).toBeDefined();
      name = app!.name;
      version = app!.version;
      expect(version).not.toBeNull();
      // The default name is the full physical name, instance ID included.
      expect(name).toStartWith("organismtest-shop-");
      expect(await ingress(host)).toEqual({ status: 200, body: "hello v1" });
    },
    DEPLOY_TIMEOUT,
  );

  test(
    "redeploys new code on update",
    async () => {
      shop.write("worker.ts", workerSource("hello v2"));
      expectSuccess("alchemy deploy", await shop.deploy());
      const app = await appFor(host);
      expect(app?.name).toBe(name);
      expect(app?.version).not.toBe(version);
      expect(await ingress(host)).toEqual({ status: 200, body: "hello v2" });
    },
    DEPLOY_TIMEOUT,
  );

  test(
    "destroy removes the App and deletes its Prefix",
    async () => {
      expect(await keys(name)).not.toBeEmpty();
      expectSuccess("alchemy destroy", await shop.destroy());
      expect((await api("GET", `/apps/${name}`)).status).toBe(404);
      expect(await keys(name)).toBeEmpty();
      expect((await ingress(host)).status).toBe(404);
    },
    DEPLOY_TIMEOUT,
  );
});

// Changing App configuration in place needs `PATCH /apps/{name}` (ticket 06).
test.todo(
  "applies an App configuration change in place",
  async () => {
    const first = `${unique("first")}.test`;
    const second = `${unique("second")}.test`;
    const shop = stack({
      "alchemy.run.ts": stackSource({ appProps: `hosts: [${JSON.stringify(first)}]` }),
      "worker.ts": workerSource("hello"),
    });
    try {
      expectSuccess("alchemy deploy", await shop.deploy());
      const before = await appFor(first);
      shop.write(
        "alchemy.run.ts",
        stackSource({ appProps: `hosts: [${JSON.stringify(second)}], nodes: 2` }),
      );
      expectSuccess("alchemy deploy", await shop.deploy());
      const after = await appFor(second);
      expect(after?.name).toBe(before!.name);
      expect(await appFor(first)).toBeUndefined();
      expect(await ingress(second)).toEqual({ status: 200, body: "hello" });
    } finally {
      await shop.dispose();
    }
  },
  DEPLOY_TIMEOUT,
);

test(
  "refuses a pinned name a live App already has",
  async () => {
    const taken = unique("taken");
    const otherHost = `${taken}.test`;
    const created = await api("POST", "/apps", { name: taken, hosts: [otherHost] });
    expect(created.status).toBe(201);
    const host = `${unique("pinned")}.test`;
    const pinned = stack({
      "alchemy.run.ts": stackSource({
        appProps: `hosts: [${JSON.stringify(host)}], name: ${JSON.stringify(taken)}`,
      }),
      "worker.ts": workerSource("not mine"),
    });
    try {
      const run = await pinned.deploy();
      expect(run.exitCode).not.toBe(0);
      expect(run.output).toContain(`can't use the name ${taken}`);
      // The live App keeps its Hosts, and nothing claims the stack's.
      expect((await api("GET", `/apps/${taken}`)).body.hosts).toEqual([otherHost]);
      expect(await appFor(host)).toBeUndefined();
    } finally {
      await pinned.dispose();
      await api("DELETE", `/apps/${taken}`);
    }
  },
  DEPLOY_TIMEOUT,
);

test(
  "refuses a Worker whose build splits into chunks at plan time",
  async () => {
    const host = `${unique("split")}.test`;
    const split = stack({
      "alchemy.run.ts": stackSource({
        // Code splitting turned back on puts the dynamic import in a chunk
        // of its own.
        workerProps: "build: { output: { codeSplitting: true } },",
        appProps: `hosts: [${JSON.stringify(host)}]`,
      }),
      "worker.ts": `
export default {
  async fetch() {
    const { greet } = await import("./lazy.ts");
    return new Response(greet());
  },
};
`,
      "lazy.ts": `export const greet = () => "lazy";`,
    });
    try {
      const artifacts = await keys("_organism/artifacts");
      const run = await split.plan();
      expect(run.exitCode).not.toBe(0);
      expect(run.output).toMatch(/Worker Api built into \d+ JavaScript chunks .*lazy-/);
      // Nothing was written: no App, no Artifact.
      expect(await appFor(host)).toBeUndefined();
      expect(await keys("_organism/artifacts")).toEqual(artifacts);
    } finally {
      await split.dispose();
    }
  },
  DEPLOY_TIMEOUT,
);

// A fresh stack plans its Worker through the create probe, which must check
// the bindings the stack registered, not just the Worker's props.
for (const [what, statement, message] of [
  [
    "a binding",
    `yield* worker.bind("Cache", { bindings: [{ type: "kv_namespace", name: "Cache", namespaceId: "cache" }] });`,
    `bindings are not supported yet (from "Cache")`,
  ],
  [
    "env contributed through a binding",
    `yield* worker.bind("Extra", { env: { GREETING: "hi" } });`,
    `env contributed through a binding is not supported yet (from "Extra")`,
  ],
] as const) {
  test(
    `refuses ${what} on a new Worker before writing anything`,
    async () => {
      const host = `${unique("bound")}.test`;
      const bound = stack({
        "alchemy.run.ts": stackSource({
          statements: statement,
          appProps: `hosts: [${JSON.stringify(host)}]`,
        }),
        "worker.ts": workerSource("bound"),
      });
      try {
        const artifacts = await keys("_organism/artifacts");
        const run = await bound.deploy();
        expect(run.exitCode).not.toBe(0);
        expect(run.output).toContain(message);
        expect(await appFor(host)).toBeUndefined();
        expect(await keys("_organism/artifacts")).toEqual(artifacts);
      } finally {
        await bound.dispose();
      }
    },
    DEPLOY_TIMEOUT,
  );
}
