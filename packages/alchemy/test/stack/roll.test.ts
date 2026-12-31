// An App whose configuration change can't Roll. The runner's third pass
// gives organismd one port block, whose Slot A the App's first Node takes
// and whose Slot B the test then holds; every other pass skips here.
import { describe, expect, test } from "bun:test";
import {
  DEPLOY_TIMEOUT,
  api,
  appFor,
  commits,
  countingProxy,
  expectSuccess,
  memoryBudgetMb,
  oneBlock,
  serve,
  stack,
  stackSource,
  workerSource,
} from "./harness.ts";

describe.skipIf(oneBlock !== undefined)("an App with two free Slots", () => {
  test(
    "applies a mixed deploy in one generation and keeps settings-only deploys independent",
    async () => {
      const shop = stack({
        "alchemy.run.ts": stackSource({}),
        "worker.ts": workerSource("hello"),
      });
      const proxy = countingProxy();
      try {
        expectSuccess("first deploy", await shop.deploy());
        const app = await appFor(shop.stage);
        const path = `/apps/${app!.name}`;
        const view = async () => (await api("GET", path)).body;
        const generation = (app: any) =>
          app.instances.find((node: any) => node.publicPort === app.port).generation;
        const patches = () => proxy.count((method, route) => method === "PATCH" && route === path);
        const before = await view();
        const memoryMb = Math.floor(memoryBudgetMb / 2);
        shop.write(
          "alchemy.run.ts",
          stackSource({
            workerProps: `organism: { memoryMb: ${memoryMb}, nodeEnv: { MODE: "mixed" } },`,
          }),
        );
        shop.write("worker.ts", workerSource("rolled"));
        expectSuccess("mixed deploy", await shop.deploy(proxy.env));
        const mixed = await view();
        expect(mixed.memoryMb).toBe(memoryMb);
        expect(mixed.env).toEqual({ MODE: "mixed" });
        expect(generation(mixed)).toBe(generation(before) + 1);
        expect(mixed.artifact).not.toBe(before.artifact);
        expect(await serve(shop.stage)).toEqual({ status: 200, body: "rolled" });
        expect(proxy.count(commits)).toBe(1);
        expect(patches()).toBe(0);

        shop.write("alchemy.run.ts", stackSource({}));
        expectSuccess("settings-only deploy", await shop.deploy(proxy.env));
        const cleared = await view();
        expect(cleared.memoryMb ?? null).toBeNull();
        expect(cleared.env ?? {}).toEqual({});
        expect(cleared.artifact).toBe(mixed.artifact);
        expect(proxy.count(commits)).toBe(1);
        expect(patches()).toBe(1);

        expectSuccess("no-op deploy", await shop.deploy(proxy.env));
        expect(generation(await view())).toBe(generation(cleared));
        expect(proxy.count(commits)).toBe(1);
        expect(patches()).toBe(1);

        const set = await api("PATCH", path, { memoryMb, env: { FOO: "bar" } });
        expect(set.status).toBe(200);
        expect(set.body.env).toEqual({ FOO: "bar" });
        expect((await api("PATCH", path, { env: {} })).status).toBe(200);
        const patched = await view();
        expect(patched.memoryMb).toBe(memoryMb);
        expect(patched.env ?? {}).toEqual({});
        expect((await api("PATCH", path, { memoryMb: null })).status).toBe(200);
        expect((await view()).memoryMb ?? null).toBeNull();
        expect((await view()).artifact).toBe(mixed.artifact);
      } finally {
        proxy.stop();
        await shop.dispose();
      }
    },
    DEPLOY_TIMEOUT,
  );
});

describe.skipIf(oneBlock === undefined)("an App on an Organism with one port block", () => {
  test(
    "fails the deploy with the failed Roll's error and keeps serving",
    async () => {
      const shop = stack({
        "alchemy.run.ts": stackSource({}),
        "worker.ts": workerSource("hello"),
      });
      let slotB: Bun.TCPSocketListener | undefined;
      try {
        expectSuccess("alchemy deploy", await shop.deploy());
        const app = await appFor(shop.stage);
        const path = `/apps/${app!.name}`;
        const before = (await api("GET", path)).body;
        expect(before.port).toBe(Number(oneBlock));
        expect(before.version).toBeString();
        const node = before.instances.find((node: any) => node.publicPort === before.port);
        expect(node).toMatchObject({ running: true, ready: true });

        // Only now, since a new App gets no block with a Slot taken.
        slotB = Bun.listen({
          hostname: "127.0.0.1",
          port: Number(oneBlock) + 2,
          socket: { data() {} },
        });

        // The deploy requests a settings change and a new Worker, but the
        // replacement Node cannot start with its Slot occupied.
        shop.write(
          "alchemy.run.ts",
          stackSource({
            workerProps: `organism: { memoryMb: ${Math.floor(memoryBudgetMb / 2)} },`,
          }),
        );
        shop.write("worker.ts", workerSource("rolled"));
        const proxy = countingProxy();
        const run = await shop.deploy(proxy.env).finally(proxy.stop);
        expect(proxy.count(commits)).toBe(1);
        expect(run.exitCode).not.toBe(0);
        expect(run.output).toContain(
          `public port ${Number(oneBlock) + 2} or operator port ${Number(oneBlock) + 3}, the Instance's slot of the App's port block, is taken`,
        );

        const view = (await api("GET", path)).body;
        expect(view).toMatchObject({
          port: before.port,
          version: before.version,
          artifact: before.artifact,
        });
        expect(view.instances.find((node: any) => node.publicPort === view.port)).toMatchObject({
          generation: node.generation,
          running: true,
          ready: true,
        });
        expect(await serve(shop.stage)).toEqual({ status: 200, body: "hello" });
        expect(view.memoryMb).toBe(before.memoryMb);
        expect(proxy.count((method, route) => method === "PATCH" && route === path)).toBe(0);
      } finally {
        slotB?.stop(true);
        await shop.dispose();
      }
    },
    DEPLOY_TIMEOUT,
  );
});
