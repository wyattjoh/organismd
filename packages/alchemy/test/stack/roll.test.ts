// An App whose configuration change can't Roll. The runner's third pass
// gives organismd one port block, whose Slot A the App's first Node takes
// and whose Slot B the runner holds; every other pass skips here.
import { describe, expect, test } from "bun:test";
import {
  DEPLOY_TIMEOUT,
  api,
  appFor,
  expectSuccess,
  oneBlock,
  serve,
  stack,
  stackSource,
  workerSource,
} from "./harness.ts";

describe.skipIf(oneBlock === undefined)("an App on an Organism with one port block", () => {
  test(
    "fails the deploy with the failed Roll's error and keeps serving",
    async () => {
      const shop = stack({
        "alchemy.run.ts": stackSource({}),
        "worker.ts": workerSource("hello"),
      });
      try {
        expectSuccess("alchemy deploy", await shop.deploy());
        const app = await appFor(shop.stage);
        const path = `/apps/${app!.name}`;
        const before = (await api("GET", path)).body;
        expect(before.port).toBe(Number(oneBlock));
        expect(before.version).toBeString();
        const node = before.nodes.find((node: any) => node.publicPort === before.port);
        expect(node).toMatchObject({ running: true, healthy: true });

        // The deploy requests a settings change and a new Worker, but the
        // replacement Node cannot start with its Slot occupied.
        shop.write(
          "alchemy.run.ts",
          stackSource({ workerProps: 'organism: { nodeEnv: { ORGANISM_TEST: "rolled" } },' }),
        );
        shop.write("worker.ts", workerSource("rolled"));
        const run = await shop.deploy();
        expect(run.exitCode).not.toBe(0);
        expect(run.output).toContain(
          `public port ${Number(oneBlock) + 2} or operator port ${Number(oneBlock) + 3}, the Node's slot of the App's port block, is taken`,
        );

        const view = (await api("GET", path)).body;
        expect(view).toMatchObject({
          port: before.port,
          version: before.version,
          artifact: before.artifact,
        });
        expect(view.nodes.find((node: any) => node.publicPort === view.port)).toMatchObject({
          generation: node.generation,
          running: true,
          healthy: true,
        });
        expect(await serve(shop.stage)).toEqual({ status: 200, body: "hello" });
        expect(view.env ?? {}).toEqual({});
      } finally {
        await shop.dispose();
      }
    },
    DEPLOY_TIMEOUT,
  );
});
