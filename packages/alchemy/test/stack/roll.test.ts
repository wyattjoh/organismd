// An App whose configuration change can't Roll. The runner runs this file
// only in its third pass, against an organismd whose `celld.portRange` holds
// one port, which the App's first Node takes; every other pass skips here.
import { describe, expect, test } from "bun:test";
import {
  api,
  appFor,
  expectSuccess,
  onePort,
  serve,
  stack,
  stackSource,
  workerSource,
} from "./harness.ts";

// A deploy starts Nodes and waits for every one to serve the new Version.
const DEPLOY_TIMEOUT = 240_000;

describe.skipIf(onePort === undefined)("an App on an Organism with one port", () => {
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
        expect((await api("GET", `/apps/${app!.name}`)).body.port).toBe(Number(onePort));

        // An explicit placementWeight Rolls the App, and its next Node finds
        // no port, so organismd refuses the PATCH before the Commit.
        shop.write("alchemy.run.ts", stackSource({ appProps: "placementWeight: 2" }));
        shop.write("worker.ts", workerSource("rolled"));
        const run = await shop.deploy();
        expect(run.exitCode).not.toBe(0);
        expect(run.output).toContain(
          `the change to App ${app!.name} was not applied: its Roll to Node 1 failed`,
        );
        expect(run.output).toContain("celld.portRange");

        const view = (await api("GET", `/apps/${app!.name}`)).body;
        expect(view.roll).toMatchObject({ state: "failed", generation: 1 });
        expect(view.placementWeight).not.toBe(2);
        expect(await serve(shop.stage)).toEqual({ status: 200, body: "hello" });
      } finally {
        await shop.dispose();
      }
    },
    DEPLOY_TIMEOUT,
  );
});
