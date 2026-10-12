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
  stack,
} from "./harness.ts";

describe("an Astro Website with sessions", () => {
  const site = stack({
    ...fixtureFiles("astro-ssr"),
    "alchemy.run.ts": `
import * as Alchemy from "alchemy";
import * as Cloudflare from "alchemy/Cloudflare";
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
