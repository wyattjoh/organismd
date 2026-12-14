// `Cloudflare.Website.EffectUI` deploys as on Cloudflare: Effect UI's source
// provider builds it, organism collapses HtmlServerVite's server handler into
// one module beside its client assets, and its prerendered pages are assets.
import { afterAll, describe, expect, test } from "bun:test";
import {
  DEPLOY_TIMEOUT,
  ORGANISM,
  attributes,
  expectSuccess,
  fetchApp,
  fixtureFiles,
  stack,
} from "./harness.ts";

/**
 * Whether `body` is the App's `page` rendered with `count`.
 */
const rendered = (body: string, page: string, count: number) =>
  body.includes(`id="page">${page}<`) && body.includes(`id="count">${count}<`);

describe("an Effect UI Website", () => {
  const site = stack({
    ...fixtureFiles("effect-ui"),
    "alchemy.run.ts": `
import * as Alchemy from "alchemy";
import * as Cloudflare from "@alchemy.run/cloudflare";
import * as Effect from "effect/Effect";
import * as Organism from ${JSON.stringify(ORGANISM)};

export const Website = Cloudflare.Website.EffectUI("Website");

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

  test(
    "serves its prerendered pages as assets and renders every other page on request",
    async () => {
      expectSuccess("alchemy deploy", await site.deploy());
      const app = (await attributes(site.stage, "Website")).organism.app;

      // Prerendered at build time, so the query doesn't change the count.
      const home = await fetchApp(app, "/?count=7");
      expect(home.status).toBe(200);
      expect(rendered(home.body, "Home", 0)).toBe(true);
      expect(home.body).toContain('id="state"');

      // No prerendered page: HtmlServerVite's handler renders it in the Worker.
      const counter = await fetchApp(app, "/counter/42?count=3");
      expect(counter.status).toBe(200);
      expect(rendered(counter.body, "Counter", 3)).toBe(true);
      expect(counter.body).toContain('id="state"');

      expect(await fetchApp(app, "/effect-ui-probe.txt")).toEqual({
        status: 200,
        body: "EFFECT_UI_STATIC_ASSET",
      });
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
