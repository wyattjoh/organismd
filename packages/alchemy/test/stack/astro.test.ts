// `Cloudflare.Website.Astro` deploys as on Cloudflare: Astro's source provider
// builds it, organism collapses its server output into one module beside its
// client assets, and its auto-provisioned session KV namespace is the App's.
import { afterAll, describe, expect, test } from "bun:test";
import {
  DEPLOY_TIMEOUT,
  ORGANISM,
  attributes,
  expectSuccess,
  fetchApp,
  fixtureFiles,
  nodeAddress,
  object,
  stack,
} from "./harness.ts";

/**
 * A stack deploying the Astro project in the fixture directory as the
 * Website `Website`.
 */
const astroStack = (fixture: string) =>
  stack({
    ...fixtureFiles(fixture),
    "alchemy.run.ts": `
import * as Alchemy from "alchemy";
import * as Cloudflare from "@alchemy.run/cloudflare";
import * as Effect from "effect/Effect";
import * as Organism from ${JSON.stringify(ORGANISM)};

export const Website = Cloudflare.Website.Astro("Website");

export default Alchemy.Stack(
  "OrganismTest",
  { providers: Organism.providers(), state: Organism.state() },
  Effect.gen(function* () {
    const website = yield* Website;
    return { url: website.url.as<string>() };
  }),
);
`,
  });

describe("an Astro Website with sessions", () => {
  const site = astroStack("astro-ssr");
  afterAll(() => site.dispose(), DEPLOY_TIMEOUT);

  let app = "";

  test(
    "serves a server-rendered page that keeps its visitor's session in KV",
    async () => {
      expectSuccess("alchemy deploy", await site.deploy());
      app = (await attributes(site.stage, "Website")).organism.app;

      const first = await fetch(`http://${await nodeAddress(app)}/`);
      expect(first.status).toBe(200);
      expect(await first.text()).toContain("Visits: 1");
      const cookie = first.headers.get("set-cookie")?.split(";")[0];
      expect(cookie).toBeDefined();

      const second = await fetch(`http://${await nodeAddress(app)}/`, {
        headers: { cookie: cookie! },
      });
      expect(await second.text()).toContain("Visits: 2");

      const asset = await fetchApp(app, "/hello.txt");
      expect(asset.status).toBe(200);
      expect(asset.body).toBe("a static file\n");
    },
    DEPLOY_TIMEOUT,
  );

  test(
    "plans no change when nothing changed",
    async () => {
      const plan = await site.plan();
      expectSuccess("alchemy plan", plan);
      expect(plan.output).toContain("Plan: no changes");
    },
    DEPLOY_TIMEOUT,
  );
});

describe("a static Astro Website", () => {
  const site = astroStack("astro-static");
  afterAll(() => site.dispose(), DEPLOY_TIMEOUT);

  let app = "";

  test(
    "serves its prerendered pages and public files",
    async () => {
      expectSuccess("alchemy deploy", await site.deploy());
      const attrs = await attributes(site.stage, "Website");
      app = attrs.organism.app;
      // Astro's Cloudflare adapter emits no server entry for
      // `output: "static"`, and the provider binds no session namespace,
      // so the site deploys as an asset-only Worker: its Artifact carries
      // its assets and no module.
      const artifact = await object(`_organism/artifacts/${attrs.organism.artifact}.json`);
      expect(artifact.module).toBeUndefined();
      expect(artifact.config.assets).toEqual({ binding: "ASSETS" });
      expect(artifact.config.kv_namespaces).toBeUndefined();
      expect(await fetchApp(app, "/")).toEqual({
        status: 200,
        body: "<!DOCTYPE html><html><body><h1>A static page</h1></body></html>",
      });
      // A known gap: celld refuses a request path ending in `/` other than
      // `/`, so a nested `docs/index.html` answers 404, as `/docs` and
      // `/docs/index.html` redirect there. This fails once celld serves it.
      for (const nested of ["/docs/", "/docs", "/docs/index.html"]) {
        expect(await fetchApp(app, nested)).toEqual({ status: 404, body: "Not found" });
      }
      expect(await fetchApp(app, "/hello.txt")).toEqual({ status: 200, body: "a static file\n" });
      expect((await fetchApp(app, "/missing")).status).toBe(404);
    },
    DEPLOY_TIMEOUT,
  );

  test(
    "plans no change when nothing changed",
    async () => {
      const plan = await site.plan();
      expectSuccess("alchemy plan", plan);
      expect(plan.output).toContain("Plan: no changes");
    },
    DEPLOY_TIMEOUT,
  );
});
