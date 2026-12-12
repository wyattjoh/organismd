import { afterAll, describe, expect, test } from "bun:test";
import {
  DEPLOY_TIMEOUT,
  api,
  appFor,
  expectSuccess,
  keys,
  serve,
  stack,
  stackSource,
  unique,
  workerSource,
} from "./harness.ts";

describe("a plain Worker deployed as an App", () => {
  const shop = stack({
    "alchemy.run.ts": stackSource({}),
    "worker.ts": workerSource("hello v1"),
  });
  afterAll(() => shop.dispose(), DEPLOY_TIMEOUT);

  let name = "";
  let version: string | null = null;

  test(
    "serves the Worker on its Node's port",
    async () => {
      expectSuccess("alchemy deploy", await shop.deploy());
      const app = await appFor(shop.stage);
      expect(app).toBeDefined();
      name = app!.name;
      version = app!.version;
      expect(version).not.toBeNull();
      // The App is named after its Worker's script, Alchemy's physical name.
      expect(name).toStartWith("organismtest-api-");
      expect(await serve(shop.stage)).toEqual({ status: 200, body: "hello v1" });
    },
    DEPLOY_TIMEOUT,
  );

  test(
    "redeploys new code on update",
    async () => {
      shop.write("worker.ts", workerSource("hello v2"));
      expectSuccess("alchemy deploy", await shop.deploy());
      const app = await appFor(shop.stage);
      expect(app?.name).toBe(name);
      expect(app?.version).not.toBe(version);
      expect(await serve(shop.stage)).toEqual({ status: 200, body: "hello v2" });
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
      expect(await appFor(shop.stage)).toBeUndefined();
    },
    DEPLOY_TIMEOUT,
  );
});

test(
  "applies an App configuration change in place",
  async () => {
    const shop = stack({
      "alchemy.run.ts": stackSource({}),
      "worker.ts": workerSource("hello"),
    });
    try {
      expectSuccess("alchemy deploy", await shop.deploy());
      const before = await appFor(shop.stage);
      shop.write(
        "alchemy.run.ts",
        stackSource({ workerProps: 'organism: { nodeEnv: { ORGANISM_TEST: "changed" } },' }),
      );
      expectSuccess("alchemy deploy", await shop.deploy());
      const after = await appFor(shop.stage);
      expect(after?.name).toBe(before!.name);
      expect((await api("GET", `/apps/${after!.name}`)).body.env).toEqual({
        ORGANISM_TEST: "changed",
      });
      expect(await serve(shop.stage)).toEqual({ status: 200, body: "hello" });
    } finally {
      await shop.dispose();
    }
  },
  DEPLOY_TIMEOUT,
);

test(
  "refuses a nodeEnv naming a setting celld removed, on create and on change",
  async () => {
    const reason = (key: string) =>
      `env: ${key} was removed in celld 0.5.0, and celld refuses to start a Node that sets it; remove it from the App's env`;
    const removed = stack({
      "alchemy.run.ts": stackSource({
        workerProps: 'organism: { nodeEnv: { CELLD_OUTPUT_GATE: "1" } },',
      }),
      "worker.ts": workerSource("hello"),
    });
    try {
      // The create is refused, so no App is left behind.
      const created = await removed.deploy();
      expect(created.exitCode).not.toBe(0);
      // The Worker's create fails with organismd's reason as its one line.
      expect(created.output).toContain(
        `[Api] fail — OrganismApiError: ${reason("CELLD_OUTPUT_GATE")}`,
      );
      expect(await appFor(removed.stage)).toBeUndefined();

      removed.write("alchemy.run.ts", stackSource({}));
      expectSuccess("alchemy deploy", await removed.deploy());
      const app = await appFor(removed.stage);
      removed.write(
        "alchemy.run.ts",
        stackSource({ workerProps: 'organism: { nodeEnv: { CELLD_VAR_GREETING: "hi" } },' }),
      );
      // The PATCH is refused, so the App keeps its env and serves on.
      const changed = await removed.deploy();
      expect(changed.exitCode).not.toBe(0);
      expect(changed.output).toContain(`OrganismApiError: ${reason("CELLD_VAR_GREETING")}`);
      expect((await api("GET", `/apps/${app!.name}`)).body.env ?? {}).toEqual({});
      expect(await serve(removed.stage)).toEqual({ status: 200, body: "hello" });
    } finally {
      await removed.dispose();
    }
  },
  DEPLOY_TIMEOUT,
);

test(
  "refuses a pinned name a live App already has",
  async () => {
    const taken = unique("taken");
    const created = await api("POST", "/apps", { name: taken });
    expect(created.status).toBe(201);
    const pinned = stack({
      "alchemy.run.ts": stackSource({ workerProps: `name: ${JSON.stringify(taken)},` }),
      "worker.ts": workerSource("not mine"),
    });
    try {
      const run = await pinned.deploy();
      expect(run.exitCode).not.toBe(0);
      expect(run.output).toContain(`deploys as App ${taken}, which another owns`);
      // The live App stays as it was, never adopted by the stack.
      const live = (await api("GET", `/apps/${taken}`)).body;
      expect(live.owner).toBeUndefined();
      expect(live.version).toBeNull();
      expect(await appFor(pinned.stage)).toBeUndefined();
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
    const split = stack({
      "alchemy.run.ts": stackSource({
        // Code splitting turned back on puts the dynamic import in a chunk
        // of its own.
        workerProps: "build: { output: { codeSplitting: true } },",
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
      expect(await appFor(split.stage)).toBeUndefined();
      expect(await keys("_organism/artifacts")).toEqual(artifacts);
    } finally {
      await split.dispose();
    }
  },
  DEPLOY_TIMEOUT,
);
