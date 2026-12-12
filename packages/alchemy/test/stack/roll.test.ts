// An App whose configuration change can't Roll. The runner runs this file
// only in its third pass, against an organismd whose `celld.portRange` holds
// one port block, whose slot A the App's first Node takes and whose slot B
// the runner holds; every other pass skips here.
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
        expect((await api("GET", `/apps/${app!.name}`)).body.port).toBe(Number(oneBlock));

        // Changing the Node env Rolls the App, and its next Node finds
        // its slot taken, so organismd refuses the PATCH before the Commit.
        shop.write(
          "alchemy.run.ts",
          stackSource({ workerProps: 'organism: { nodeEnv: { ORGANISM_TEST: "rolled" } },' }),
        );
        shop.write("worker.ts", workerSource("rolled"));
        const run = await shop.deploy();
        expect(run.exitCode).not.toBe(0);
        expect(run.output).toContain(
          `the change to App ${app!.name} was not applied: its Roll to Node 1 failed`,
        );
        expect(run.output).toContain(`public port ${Number(oneBlock) + 2}`);

        const view = (await api("GET", `/apps/${app!.name}`)).body;
        expect(view.roll).toMatchObject({ state: "failed", generation: 1 });
        expect(view.env ?? {}).toEqual({});
        expect(await serve(shop.stage)).toEqual({ status: 200, body: "hello" });
      } finally {
        await shop.dispose();
      }
    },
    DEPLOY_TIMEOUT,
  );
});
