// An Organism without Tailscale. The runner runs this file only in its second
// pass, against an organismd with no `tailscale` config; the first pass's
// Organism has Tailscale, so it skips here.
import { afterAll, describe, expect, test } from "bun:test";
import { readFileSync } from "node:fs";
import {
  DEPLOY_TIMEOUT,
  api,
  attributes,
  expectKnownFailure,
  expectSuccess,
  pollUntil,
  stack,
  stackSource,
  tailscaleEnabled,
  workerSource,
} from "./harness.ts";

describe.skipIf(tailscaleEnabled)("an App on an Organism without Tailscale", () => {
  const shop = stack({
    "alchemy.run.ts": stackSource({}),
    "worker.ts": workerSource("hello"),
  });
  afterAll(() => shop.dispose(), DEPLOY_TIMEOUT);

  test(
    "is reached on its Node's port and has no service",
    async () => {
      expect((await api("GET", "/status")).body.tailscale.enabled).toBe(false);
      expectSuccess("alchemy deploy", await shop.deploy());
      const attrs = await attributes(shop.stage, "Api");
      const view = (await api("GET", `/apps/${attrs.organism.app}`)).body;
      expect(attrs.organism.port).toBe(view.port);
      expect(attrs.url).toBe(`http://127.0.0.1:${view.port}`);
      expect(attrs.urls).toEqual([attrs.url]);
      expect(attrs.organism.service?.url).toBeUndefined();
      expect(view.workers.map((worker: any) => worker.service?.url)).toEqual([undefined]);
      const response = await fetch(attrs.url);
      expect({ status: response.status, body: await response.text() }).toEqual({
        status: 200,
        body: "hello",
      });
    },
    DEPLOY_TIMEOUT,
  );
});

describe.skipIf(tailscaleEnabled)("tags on an Organism without Tailscale", () => {
  for (const setting of ["tags", "appTags"]) {
    test(
      `refuses ${setting} at plan time`,
      async () => {
        const shop = stack({
          "alchemy.run.ts": stackSource({
            workerProps: `organism: { tailscale: { ${setting}: ["tag:shop"] } },`,
          }),
          "worker.ts": workerSource("hello"),
        });
        try {
          const run = await shop.plan();
          expect(run.exitCode).not.toBe(0);
          expect(run.output).toContain("this Organism runs no Tailscale");
        } finally {
          await shop.dispose();
        }
      },
      DEPLOY_TIMEOUT,
    );
  }
});

describe.skipIf(tailscaleEnabled)("a deployed Worker's console output", () => {
  const logger = stack({
    "alchemy.run.ts": stackSource({}),
    "worker.ts": `
console.log("module evaluated");

export default {
  fetch() {
    console.error("request failed\\nat line two");
    return new Response("logged");
  },
};
`,
  });
  afterAll(() => logger.dispose(), DEPLOY_TIMEOUT);

  test.skipIf(process.env.ORGANISM_TEST_DAEMON_LOG === undefined)(
    "reaches organismd's log tagged with the Worker's script, line by line",
    async () => {
      expectSuccess("alchemy deploy", await logger.deploy());
      const attrs = await attributes(logger.stage, "Api");
      expect(await (await fetch(attrs.url)).text()).toBe("logged");
      const tag = `[organism:${attrs.workerName}] `;
      // organismd forwards each Node line as `[<app>/<node>] <line>`, whatever
      // format the runtime logs in, so match the tag anywhere in the line.
      const tagged = () =>
        Promise.resolve(
          readFileSync(process.env.ORGANISM_TEST_DAEMON_LOG!, "utf8")
            .split("\n")
            .filter((line) => line.startsWith(`[${attrs.organism.app}/`) && line.includes(tag)),
        );
      // Known limitation (INFRA-483): native workerd's Worker log capture is
      // disabled, so no tagged lines reach organismd's log. Pin that outside the
      // wrapper; the live assertion inside fails loudly once capture lands.
      expect(
        await pollUntil(tagged, (found) => found.length > 0, { timeoutMs: 5_000, intervalMs: 250 }),
      ).toEqual([]);
      await expectKnownFailure("INFRA-483", async () => {
        const lines = await pollUntil(tagged, (found) => found.length >= 3, {
          timeoutMs: 30_000,
          intervalMs: 250,
        });
        for (const text of ["module evaluated", "request failed", "at line two"]) {
          expect(lines.some((line) => line.includes(`${tag}${text}`))).toBe(true);
        }
      });
    },
    DEPLOY_TIMEOUT,
  );
});
