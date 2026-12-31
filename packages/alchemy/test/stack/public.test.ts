import { afterAll, describe, expect, test } from "bun:test";
import {
  DEPLOY_TIMEOUT,
  ORGANISM,
  api,
  appFor,
  attributes,
  expectSuccess,
  fetchHost,
  stack,
  stackSource,
  unique,
  workerSource,
} from "./harness.ts";

// The domain the stack runner's organismd serves public hostnames under.
const DOMAIN = "example.test";

describe("a Worker's public hostname", () => {
  const label = unique("pub");
  const first = `${label}.${DOMAIN}`;
  const second = `${label}-2.${DOMAIN}`;
  const source = (domain: string) => stackSource({ workerProps: domain });
  const shop = stack({
    "alchemy.run.ts": source(`domain: ${JSON.stringify(first)},`),
    "worker.ts": workerSource("hello"),
  });
  afterAll(() => shop.dispose(), DEPLOY_TIMEOUT);
  // Whether the plan updates the Worker in place.
  const plansUpdate = async () => {
    const plan = await shop.plan();
    expectSuccess("alchemy plan", plan);
    return plan.output.includes("[Api] update") && !plan.output.includes("[Api] replace");
  };
  const hostnames = async () =>
    (await api("GET", `/apps/${name}`)).body.workers.map((worker: any) => worker.public?.hostnames);

  let name = "";
  let generation = 0;

  test(
    "set on create",
    async () => {
      expectSuccess("alchemy deploy", await shop.deploy());
      name = (await appFor(shop.stage))!.name;
      const node = (await api("GET", `/apps/${name}`)).body.instances[0];
      expect(node).toMatchObject({ running: true, ready: true });
      generation = node.generation;
      expect(await hostnames()).toEqual([[first]]);
      const attrs = await attributes(shop.stage, "Api");
      expect(attrs.url).toBe(`https://${first}`);
      expect(attrs.organism.public).toEqual({ hostnames: [first], urls: [`https://${first}`] });
    },
    DEPLOY_TIMEOUT,
  );

  test(
    "Rolls to change the hostname without replacing the App",
    async () => {
      shop.write("alchemy.run.ts", source(`domain: ${JSON.stringify(second)},`));
      expect(await plansUpdate()).toBe(true);
      expectSuccess("alchemy deploy", await shop.deploy());
      const app = (await api("GET", `/apps/${name}`)).body;
      expect(app.name).toBe(name);
      const node = app.instances.find((node: any) => node.running && node.ready);
      expect(node).toBeDefined();
      expect(node.generation).toBeGreaterThan(generation);
      generation = node.generation;
      expect(await hostnames()).toEqual([[second]]);
      expect((await attributes(shop.stage, "Api")).url).toBe(`https://${second}`);
    },
    DEPLOY_TIMEOUT,
  );

  test(
    "clear when removed",
    async () => {
      shop.write("alchemy.run.ts", source(""));
      expect(await plansUpdate()).toBe(true);
      expectSuccess("alchemy deploy", await shop.deploy());
      const app = (await api("GET", `/apps/${name}`)).body;
      expect(app.name).toBe(name);
      const node = app.instances.find((node: any) => node.running && node.ready);
      expect(node).toBeDefined();
      expect(node.generation).toBeGreaterThan(generation);
      generation = node.generation;
      expect(await hostnames()).toEqual([undefined]);
      const attrs = await attributes(shop.stage, "Api");
      expect(attrs.organism.public).toBeUndefined();
      expect(attrs.url).not.toStartWith(`https://${label}`);
    },
    DEPLOY_TIMEOUT,
  );

  test(
    "refuse a hostname that isn't a DNS name at plan time",
    async () => {
      shop.write("alchemy.run.ts", source(`domain: "a_b.${DOMAIN}",`));
      const run = await shop.plan();
      expect(run.exitCode).not.toBe(0);
      expect(run.output).toContain(`\`domain\`: "a_b.${DOMAIN}" is not a valid DNS name`);
      expect(await hostnames()).toEqual([undefined]);
    },
    DEPLOY_TIMEOUT,
  );
});

describe("a public hostname on a member of a routed App", () => {
  const hostname = `${unique("member")}.${DOMAIN}`;
  const shop = stack({
    "alchemy.run.ts": `
import * as Alchemy from "alchemy";
import * as Cloudflare from "@alchemy.run/cloudflare";
import * as Effect from "effect/Effect";
import * as Organism from ${JSON.stringify(ORGANISM)};

export default Alchemy.Stack(
  "OrganismTest",
  { providers: Organism.providers(), state: Organism.state() },
  Effect.gen(function* () {
    const greeter = yield* Cloudflare.Worker("Greeter", {
      main: "./greeter.js",
      compatibility: { date: "2026-09-01" },
      domain: ${JSON.stringify(hostname)},
      env: { SELF: Cloudflare.Worker.URL },
    });
    const api = yield* Cloudflare.Worker("Api", {
      main: "./api.js",
      compatibility: { date: "2026-09-01" },
      env: { GREETER: greeter },
    });
    return { url: api.url };
  }),
);
`,
    "api.js": `export default { fetch() { return new Response("api"); } };`,
    "greeter.js": `export default { fetch(request, env) { return new Response("greeter " + env.SELF); } };`,
  });
  afterAll(() => shop.dispose(), DEPLOY_TIMEOUT);

  test(
    "serves that member, not the primary Worker, at its hostname",
    async () => {
      expectSuccess("alchemy deploy", await shop.deploy());
      const name = (await attributes(shop.stage, "Api")).workerName;
      // Pingap forwards the hostname's Host to the App's Node unchanged.
      expect((await fetchHost(name, hostname)).body).toBe(`greeter https://${hostname}`);
      expect((await fetchHost(name, `elsewhere.${DOMAIN}`)).body).toBe("api");
      expect((await attributes(shop.stage, "Greeter")).url).toBe(`https://${hostname}`);
    },
    DEPLOY_TIMEOUT,
  );
});
