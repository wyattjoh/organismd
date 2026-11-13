// A Worker that binds no other Worker, and that none binds, is its own
// App, as a Cloudflare Worker is its own deploy unit. The runner runs
// this file in both its first pass, on an Organism with Tailscale, and its
// second, on one without.
import { afterAll, describe, expect, test } from "bun:test";
import {
  DEPLOY_TIMEOUT,
  ORGANISM,
  api,
  appFor,
  attributes,
  expectSuccess,
  fetchApp,
  fixture,
  fetchHost,
  keys,
  pingapRoutes,
  pollUntil,
  stack,
  tailscaleEnabled,
  tailscaleService,
  unique,
  workerSource,
} from "./harness.ts";

// The fake tailscaled's MagicDNS suffix.
const SUFFIX = "fake-tailnet.ts.net";

// The domain the runner's first pass serves public hostnames under; its
// second pass has no public endpoint.
const DOMAIN = "example.test";

/**
 * The source of an `alchemy.run.ts` that only yields the Worker `Web`, with
 * `workerProps` spliced into its props, and returns its `url`.
 */
const loneSource = (workerProps = "") => `
import * as Alchemy from "alchemy";
import * as Cloudflare from "@alchemy.run/cloudflare";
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

describe("a lone Worker with a domain", () => {
  const label = unique("dom");
  const name = `${label}.${DOMAIN}`;
  const alias = `${label}-www.${DOMAIN}`;
  const domain = `domain: { name: ${JSON.stringify(name)}, aliases: [${JSON.stringify(alias)}] },`;
  const web = stack({
    "alchemy.run.ts": loneSource(domain),
    "worker.ts": workerSource("public"),
  });
  afterAll(() => web.dispose(), DEPLOY_TIMEOUT);

  if (!tailscaleEnabled) {
    test(
      "is refused at plan time on an Organism without a public endpoint",
      async () => {
        const run = await web.plan();
        expect(run.exitCode).not.toBe(0);
        expect(run.output).toContain(
          "Worker Web: `domain` needs the Organism's public endpoint, which it doesn't run",
        );
      },
      DEPLOY_TIMEOUT,
    );
    return;
  }

  let app = "";

  test(
    "is served on each hostname, which comes first in its urls",
    async () => {
      expectSuccess("alchemy deploy", await web.deploy());
      app = (await attributes(web.stage, "Web")).workerName;
      const view = (await api("GET", `/apps/${app}`)).body;
      expect(view.workers.map((worker: any) => worker.public?.hostnames)).toEqual([[name, alias]]);
      const attrs = await attributes(web.stage, "Web");
      expect(attrs.url).toBe(`https://${name}`);
      expect(attrs.urls).toEqual([
        `https://${name}`,
        `https://${alias}`,
        `https://${app}.${SUFFIX}`,
        `http://127.0.0.1:${view.port}`,
      ]);
      expect(attrs.domain).toEqual({ name, aliases: [alias], redirects: [] });
      expect((await outputs(web.stage)).url).toBe(`https://${name}`);
      // Pingap routes each hostname to the App's Node, which serves it.
      const routes = await pollUntil(
        async () => pingapRoutes(),
        (routes) => routes[name] !== undefined && routes[alias] !== undefined,
        { timeoutMs: 30_000, intervalMs: 250 },
      );
      for (const hostname of [name, alias]) {
        expect(routes[hostname]).toBe(`127.0.0.1:${view.port}`);
        expect(await fetchHost(app, hostname)).toEqual({ status: 200, body: "public" });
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
    },
    DEPLOY_TIMEOUT,
  );

  test(
    "drops an alias it no longer names",
    async () => {
      web.write("alchemy.run.ts", loneSource(`domain: ${JSON.stringify(name)},`));
      expectSuccess("alchemy deploy", await web.deploy());
      const view = (await api("GET", `/apps/${app}`)).body;
      expect(view.workers.map((worker: any) => worker.public?.hostnames)).toEqual([[name]]);
      const attrs = await attributes(web.stage, "Web");
      expect(attrs.urls[0]).toBe(`https://${name}`);
      expect(attrs.urls).not.toContain(`https://${alias}`);
      const routes = await pollUntil(
        async () => pingapRoutes(),
        (routes) => routes[alias] === undefined,
        { timeoutMs: 30_000, intervalMs: 250 },
      );
      expect(routes[name]).toBe(`127.0.0.1:${view.port}`);
    },
    DEPLOY_TIMEOUT,
  );

  test(
    "refuses a hostname that isn't one label under a public domain at plan time",
    async () => {
      web.write("alchemy.run.ts", loneSource(`domain: "shop.example.com",`));
      const run = await web.plan();
      expect(run.exitCode).not.toBe(0);
      expect(run.output).toContain(
        "Worker Web: `domain`: shop.example.com is not one label under a public domain of this Organism (example.test)",
      );
    },
    DEPLOY_TIMEOUT,
  );
});

// The Worker's own URL, which `Cloudflare.Worker.URL` binds before the build.
const selfUrlWorker = `
export default {
  fetch(_request, env) {
    return new Response(env.PUBLIC_URL);
  },
};
`;

describe("a lone Worker binding Worker.URL", () => {
  const web = stack({
    "alchemy.run.ts": loneSource("env: { PUBLIC_URL: Cloudflare.Worker.URL },"),
    "worker.ts": selfUrlWorker,
  });
  afterAll(() => web.dispose(), DEPLOY_TIMEOUT);

  if (!tailscaleEnabled) {
    test(
      "is refused before anything is deployed on an Organism that gives it no URL",
      async () => {
        // A new Worker whose \`env\` holds \`Worker.URL\`, an Effect, gets no
        // plan-time \`read\` from Alchemy, so its reconcile refuses it.
        const run = await web.deploy();
        expect(run.exitCode).not.toBe(0);
        expect(run.output).toContain(
          "Worker Web: `Worker.URL` (PUBLIC_URL) needs a URL of the Worker's own, and this Organism runs no Tailscale",
        );
        expect((await attributes(web.stage, "Web"))?.organism).toBeUndefined();
      },
      DEPLOY_TIMEOUT,
    );
    return;
  }

  let app = "";

  test(
    "reads its own Service URL",
    async () => {
      expectSuccess("alchemy deploy", await web.deploy());
      app = (await attributes(web.stage, "Web")).workerName;
      expect((await attributes(web.stage, "Web")).url).toBe(`https://${app}.${SUFFIX}`);
      expect(await fetchApp(app)).toEqual({ status: 200, body: `https://${app}.${SUFFIX}` });
      const plan = await web.plan();
      expectSuccess("alchemy plan", plan);
      expect(plan.output).toContain("Plan: no changes");
    },
    DEPLOY_TIMEOUT,
  );

  test(
    "reads its public hostname once it has a domain",
    async () => {
      const hostname = `${unique("self")}.${DOMAIN}`;
      web.write(
        "alchemy.run.ts",
        loneSource(
          `env: { PUBLIC_URL: Cloudflare.Worker.URL }, domain: ${JSON.stringify(hostname)},`,
        ),
      );
      expectSuccess("alchemy deploy", await web.deploy());
      expect(await fetchApp(app)).toEqual({ status: 200, body: `https://${hostname}` });
    },
    DEPLOY_TIMEOUT,
  );

  test(
    "is refused at plan time with no URL of its own",
    async () => {
      web.write(
        "alchemy.run.ts",
        loneSource("env: { PUBLIC_URL: Cloudflare.Worker.URL }, workersDev: false,"),
      );
      const run = await web.plan();
      expect(run.exitCode).not.toBe(0);
      expect(run.output).toContain(
        "Worker Web: `Worker.URL` (PUBLIC_URL) needs a URL of the Worker's own; leave `workersDev` on or set a `domain`",
      );
    },
    DEPLOY_TIMEOUT,
  );
});

describe("an Effect-native Worker yielding Worker.URL", () => {
  const web = stack({
    "alchemy.run.ts": `
import * as Alchemy from "alchemy";
import * as Effect from "effect/Effect";
import * as Organism from ${JSON.stringify(ORGANISM)};
import Web from "./worker.ts";

export default Alchemy.Stack(
  "OrganismTest",
  { providers: Organism.providers(), state: Organism.state() },
  Effect.gen(function* () {
    const web = yield* Web;
    return { url: web.url };
  }),
);
`,
    "worker.ts": fixture("self-url-effect-worker.ts"),
  });
  afterAll(() => web.dispose(), DEPLOY_TIMEOUT);

  test.skipIf(!tailscaleEnabled)(
    "reads its own URL at request time",
    async () => {
      expectSuccess("alchemy deploy", await web.deploy());
      const app = (await attributes(web.stage, "Web")).workerName;
      expect((await outputs(web.stage)).url).toBe(`https://${app}.${SUFFIX}`);
      expect(await fetchApp(app)).toEqual({ status: 200, body: `https://${app}.${SUFFIX}` });
    },
    DEPLOY_TIMEOUT,
  );

  test.skipIf(tailscaleEnabled)(
    "is refused at plan time on an Organism that gives it no URL",
    async () => {
      const run = await web.plan();
      expect(run.exitCode).not.toBe(0);
      expect(run.output).toContain(
        "Worker Web: `Worker.URL` (WORKER_URL) needs a URL of the Worker's own, and this Organism runs no Tailscale",
      );
    },
    DEPLOY_TIMEOUT,
  );
});

describe("a deployed Worker whose pinned name changes", () => {
  const first = unique("pinned");
  const second = unique("renamed");
  const web = stack({
    "alchemy.run.ts": loneSource(`name: ${JSON.stringify(first)},`),
    "worker.ts": workerSource("pinned"),
  });
  afterAll(async () => {
    web.write("alchemy.run.ts", loneSource(`name: ${JSON.stringify(first)},`));
    await web.dispose();
  }, DEPLOY_TIMEOUT);

  test(
    "deploys under its pinned name",
    async () => {
      expectSuccess("alchemy deploy", await web.deploy());
      expect((await appFor(web.stage, "Web"))?.name).toBe(first);
    },
    DEPLOY_TIMEOUT,
  );

  test(
    "refuses a new pin at plan time, before anything is written",
    async () => {
      const artifacts = await keys("_organism/artifacts");
      web.write("alchemy.run.ts", loneSource(`name: ${JSON.stringify(second)},`));
      const run = await web.plan();
      expect(run.exitCode).not.toBe(0);
      expect(run.output).toContain(
        `Worker Web: its pinned name ${JSON.stringify(second)} would replace the name it is deployed under, ${JSON.stringify(first)}`,
      );
      expect((await appFor(web.stage, "Web"))?.name).toBe(first);
      expect(await keys("_organism/artifacts")).toEqual(artifacts);
    },
    DEPLOY_TIMEOUT,
  );
});
