// A Worker no `Organism.App` claims and that binds no other Worker is its
// own App, as a Cloudflare Worker is its own deploy unit. The runner runs
// this file in both its first pass, on an Organism with Tailscale, and its
// second, on one without.
import { afterAll, describe, expect, test } from "bun:test";
import {
  DEPLOY_TIMEOUT,
  ORGANISM,
  api,
  attributes,
  expectSuccess,
  fetchApp,
  keys,
  pollUntil,
  stack,
  tailscaleEnabled,
  tailscaleService,
  workerSource,
} from "./harness.ts";

// The fake tailscaled's MagicDNS suffix.
const SUFFIX = "fake-tailnet.ts.net";

/**
 * The source of an `alchemy.run.ts` that only yields the Worker `Web`, with
 * `workerProps` spliced into its props, and returns its `url`.
 */
const loneSource = (workerProps = "") => `
import * as Alchemy from "alchemy";
import * as Cloudflare from "alchemy/Cloudflare";
import * as Effect from "effect/Effect";
import * as Organism from ${JSON.stringify(ORGANISM)};

export default Alchemy.Stack(
  "OrganismTest",
  { providers: Organism.providers(), state: Organism.state() },
  Effect.gen(function* () {
    const web = yield* Cloudflare.Worker("Web", {
      main: "./worker.ts",
      compatibility: { date: "2026-09-01" },
      ${workerProps}
    });
    return { url: web.url };
  }),
);
`;

/**
 * The stack outputs Alchemy recorded for `stage`.
 */
const outputs = async (stage: string): Promise<any> =>
  (await api("GET", `/state/stacks/OrganismTest/stages/${stage}/output`)).body;

/**
 * The Tailscale Service `svc:<name>` as the fake Tailscale API has it, once
 * organismd defines it or 30 s pass.
 */
const definedService = (name: string) =>
  pollUntil(
    () => tailscaleService(`svc:${name}`),
    (service) => service !== undefined,
    { timeoutMs: 30_000, intervalMs: 250 },
  );

describe("a lone Worker", () => {
  const web = stack({
    "alchemy.run.ts": loneSource(),
    "worker.ts": workerSource("hello"),
  });
  afterAll(() => web.dispose(), DEPLOY_TIMEOUT);

  let name = "";
  let version: string | null = null;

  test(
    "deploys as its own App and serves at its url",
    async () => {
      expectSuccess("alchemy deploy", await web.deploy());
      name = (await attributes(web.stage, "Web")).workerName;
      const view = (await api("GET", `/apps/${name}`)).body;
      expect(view.owner).toStartWith(`alchemy:OrganismTest/${web.stage}/Web/`);
      version = view.version;
      expect(version).not.toBeNull();
      const { url } = await outputs(web.stage);
      if (tailscaleEnabled) {
        // The fake tailnet's Serve proxy isn't reachable from here, so the
        // Worker is reached on its Node's port.
        expect(url).toBe(`https://${name}.${SUFFIX}`);
        expect(view.workers.map((worker: any) => worker.service?.service)).toEqual([`svc:${name}`]);
        expect(await definedService(name)).toBeDefined();
        expect(await fetchApp(name)).toEqual({ status: 200, body: "hello" });
      } else {
        expect(url).toBe(`http://127.0.0.1:${view.port}`);
        const response = await fetch(url);
        expect({ status: response.status, body: await response.text() }).toEqual({
          status: 200,
          body: "hello",
        });
      }
    },
    DEPLOY_TIMEOUT,
  );

  test(
    "plans no change when nothing changed",
    async () => {
      const plan = await web.plan();
      expectSuccess("alchemy plan", plan);
      expect(plan.output).toContain("Plan: no changes");
      expectSuccess("alchemy deploy", await web.deploy());
      expect((await api("GET", `/apps/${name}`)).body.version).toBe(version);
    },
    DEPLOY_TIMEOUT,
  );

  test(
    "destroy deletes its App and Prefix",
    async () => {
      expect(await keys(name)).not.toBeEmpty();
      expectSuccess("alchemy destroy", await web.destroy());
      expect((await api("GET", `/apps/${name}`)).status).toBe(404);
      expect(await keys(name)).toBeEmpty();
    },
    DEPLOY_TIMEOUT,
  );
});

test(
  "a lone Worker with workersDev: false has no Service and a loopback url",
  async () => {
    const web = stack({
      "alchemy.run.ts": loneSource("workersDev: false,"),
      "worker.ts": workerSource("private"),
    });
    try {
      expectSuccess("alchemy deploy", await web.deploy());
      const name = (await attributes(web.stage, "Web")).workerName;
      const view = (await api("GET", `/apps/${name}`)).body;
      expect(view.workers.map((worker: any) => worker.service)).toEqual([undefined]);
      const { url } = await outputs(web.stage);
      expect(url).toBe(`http://127.0.0.1:${view.port}`);
      const response = await fetch(url);
      expect({ status: response.status, body: await response.text() }).toEqual({
        status: 200,
        body: "private",
      });
    } finally {
      await web.dispose();
    }
  },
  DEPLOY_TIMEOUT,
);
