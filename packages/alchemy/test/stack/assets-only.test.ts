// A Worker with no server bundle serves only its static assets: a Vite SPA,
// a Foldkit app or a StaticSite alone in its App deploys as organismd's
// asset-only project, which honors its `notFoundHandling` and
// `htmlHandling`, and one bound into a routed App answers every request from
// its assets through its own Service.
import { afterAll, describe, expect, test } from "bun:test";
import { request } from "node:http";
import {
  DEPLOY_TIMEOUT,
  ORGANISM,
  attributes,
  expectSuccess,
  fetchApp,
  fixtureFiles,
  nodeAddress,
  stack,
} from "./harness.ts";

/**
 * The source of an `alchemy.run.ts` declaring `declarations` (among them a
 * Website `Website`) that yields `yielded` and returns its `url`.
 */
const stackOf = (declarations: string, yielded = "Website") => `
import * as Alchemy from "alchemy";
import * as Cloudflare from "@alchemy.run/cloudflare";
import * as Effect from "effect/Effect";
import * as Organism from ${JSON.stringify(ORGANISM)};

${declarations}

export default Alchemy.Stack(
  "OrganismTest",
  { providers: Organism.providers(), state: Organism.state() },
  Effect.gen(function* () {
    const worker = yield* ${yielded};
    return { url: worker.url.as<string>() };
  }),
);
`;

/**
 * Sends `GET route` to App `name`'s Node with the Host `host`, as Tailscale
 * Serve does for a request to one of its Services.
 */
const fetchAs = async (name: string, host: string, route = "/") => {
  const [hostname, port] = (await nodeAddress(name)).split(":");
  return new Promise<{ status: number; body: string }>((resolve, reject) => {
    request({ hostname, port, path: route, headers: { host } }, (response) => {
      let body = "";
      response.on("data", (chunk) => (body += chunk));
      response.on("end", () => resolve({ status: response.statusCode!, body }));
    })
      .on("error", reject)
      .end();
  });
};

/**
 * The client script the SPA page of App `app` loads, read from the App.
 */
const clientScript = async (app: string) => {
  const page = await fetchApp(app);
  const src = page.body.match(/src="(\/assets\/[^"]+\.js)"/)?.[1];
  if (src === undefined) {
    throw new Error(`no client script in ${JSON.stringify(page)}`);
  }
  return fetchApp(app, src);
};

for (const [kind, declaration] of [
  [
    "a Vite SPA",
    `Cloudflare.Website.Vite("Website", {
  assets: { notFoundHandling: "single-page-application" },
  env: { VITE_GREETING: "inlined at build time" },
})`,
  ],
  // Foldkit's Website falls back to the SPA's page by default.
  [
    "a Foldkit app",
    `Cloudflare.Website.Foldkit("Website", { env: { VITE_GREETING: "inlined at build time" } })`,
  ],
] as const) {
  describe(`${kind} alone in its App`, () => {
    const site = stack({
      ...fixtureFiles("vite-spa"),
      "alchemy.run.ts": stackOf(`export const Website = ${declaration};`),
    });
    afterAll(() => site.dispose(), DEPLOY_TIMEOUT);

    test(
      "serves its client assets with the SPA fallback, and plans no change after",
      async () => {
        expectSuccess("alchemy deploy", await site.deploy());
        const app = (await attributes(site.stage, "Website")).organism.app;
        const page = await fetchApp(app);
        expect(page.status).toBe(200);
        expect(page.body).toContain('<script type="module"');
        const script = await clientScript(app);
        expect(script.status).toBe(200);
        expect(script.body).toContain("inlined at build time");
        // A route no asset serves gets the SPA's page.
        expect(await fetchApp(app, "/some/client/route")).toEqual(page);

        const plan = await site.plan();
        expectSuccess("alchemy plan", plan);
        expect(plan.output).toContain("Plan: no changes");
      },
      DEPLOY_TIMEOUT,
    );
  });
}

describe("a Vite SPA asking to run its Worker first", () => {
  const site = stack({
    ...fixtureFiles("vite-spa"),
    "alchemy.run.ts": stackOf(`
export const Website = Cloudflare.Website.Vite("Website", {
  assets: { notFoundHandling: "single-page-application", runWorkerFirst: true },
});
`),
  });
  afterAll(() => site.dispose(), DEPLOY_TIMEOUT);

  test(
    "is refused at plan time",
    async () => {
      const plan = await site.plan();
      expect(plan.exitCode).not.toBe(0);
      expect(plan.output).toContain("serves only static assets");
      expect(plan.output).toContain("assets.runWorkerFirst");
    },
    DEPLOY_TIMEOUT,
  );
});

describe("a Vite SPA bound into a routed App", () => {
  const site = stack({
    ...fixtureFiles("vite-spa"),
    "api.js": `export default {
  fetch(request, env) {
    const url = new URL(request.url);
    return url.pathname === "/site" ? env.SITE.fetch(new URL("/", url)) : new Response("api");
  },
};`,
    "alchemy.run.ts": stackOf(
      `
export const Website = Cloudflare.Website.Vite("Website", {
  assets: { notFoundHandling: "single-page-application" },
});

export const Api = Cloudflare.Worker("Api", {
  main: "./api.js",
  compatibility: { date: "2026-09-01" },
  env: { SITE: Website },
});
`,
      "Api",
    ),
  });
  afterAll(() => site.dispose(), DEPLOY_TIMEOUT);

  test(
    "serves the SPA through its own Service and to the Worker binding it",
    async () => {
      expectSuccess("alchemy deploy", await site.deploy());
      const app = (await attributes(site.stage, "Api")).workerName;
      const website = (await attributes(site.stage, "Website")).workerName;
      const host = `${website}.fake-tailnet.ts.net`;
      const page = await fetchAs(app, host);
      expect(page.status).toBe(200);
      expect(page.body).toContain('<script type="module"');
      expect(await fetchAs(app, host, "/some/client/route")).toEqual(page);
      expect((await fetchAs(app, "elsewhere.example")).body).toBe("api");
      expect((await fetchAs(app, "elsewhere.example", "/site")).body).toBe(page.body);

      const plan = await site.plan();
      expectSuccess("alchemy plan", plan);
      expect(plan.output).toContain("Plan: no changes");
    },
    DEPLOY_TIMEOUT,
  );
});

describe("a StaticSite", () => {
  const site = stack({
    ".gitignore": "dist\nhome\n",
    "build.sh": "mkdir -p dist && cp pages/*.html dist/\n",
    "pages/index.html": "<h1>built by its command</h1>",
    "pages/about.html": "<h1>about</h1>",
    "pages/404.html": "<h1>no such page</h1>",
    "alchemy.run.ts": stackOf(`
export const Website = Cloudflare.Website.StaticSite("Website", {
  command: "sh build.sh",
  outdir: "dist",
  assets: { notFoundHandling: "404-page" },
});
`),
  });
  afterAll(() => site.dispose(), DEPLOY_TIMEOUT);

  test(
    "runs its build and serves the output, and plans no change after",
    async () => {
      expectSuccess("alchemy deploy", await site.deploy());
      const app = (await attributes(site.stage, "Website")).organism.app;
      expect(await fetchApp(app)).toEqual({ status: 200, body: "<h1>built by its command</h1>" });
      expect(await fetchApp(app, "/about")).toEqual({ status: 200, body: "<h1>about</h1>" });
      expect(await fetchApp(app, "/missing")).toEqual({
        status: 404,
        body: "<h1>no such page</h1>",
      });

      const plan = await site.plan();
      expectSuccess("alchemy plan", plan);
      expect(plan.output).toContain("Plan: no changes");
    },
    DEPLOY_TIMEOUT,
  );
});
