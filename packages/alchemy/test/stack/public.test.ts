import { afterAll, describe, expect, test } from "bun:test";
import {
  DEPLOY_TIMEOUT,
  api,
  appFor,
  attributes,
  expectSuccess,
  stack,
  stackSource,
  unique,
  workerSource,
} from "./harness.ts";

// The domain the stack runner's organismd serves public hostnames under.
const DOMAIN = "example.test";

describe("an App's public endpoint", () => {
  const label = unique("pub");
  const first = `${label}.${DOMAIN}`;
  const second = `${label}-2.${DOMAIN}`;
  const source = (endpoint: string) => stackSource({ appProps: endpoint });
  const shop = stack({
    "alchemy.run.ts": source(`public: { hostname: ${JSON.stringify(first)} }`),
    "worker.ts": workerSource("hello"),
  });
  afterAll(() => shop.dispose(), DEPLOY_TIMEOUT);
  // Whether the plan updates the App in place.
  const plansUpdate = async () => {
    const plan = await shop.plan();
    expectSuccess("alchemy plan", plan);
    return plan.output.includes("[Shop] update") && !plan.output.includes("[Shop] replace");
  };
  const view = async () => (await api("GET", `/apps/${name}`)).body;

  let name = "";
  let pids: unknown[] = [];

  test(
    "set on create",
    async () => {
      expectSuccess("alchemy deploy", await shop.deploy());
      name = (await appFor(shop.stage))!.name;
      const app = await view();
      pids = app.nodes.map((node: any) => node.pid);
      expect(app.public.hostname).toBe(first);
      const attrs = await attributes(shop.stage, "Shop");
      expect(attrs.public).toEqual({ hostname: first });
      expect(attrs.publicHostname).toBe(first);
      expect(attrs.publicUrl).toBe(`https://${first}`);
    },
    DEPLOY_TIMEOUT,
  );

  test(
    "change in place, without replacing the App or restarting its Nodes",
    async () => {
      shop.write("alchemy.run.ts", source(`public: { hostname: ${JSON.stringify(second)} }`));
      expect(await plansUpdate()).toBe(true);
      expectSuccess("alchemy deploy", await shop.deploy());
      const app = await view();
      expect(app.name).toBe(name);
      expect(app.nodes.map((node: any) => node.pid)).toEqual(pids);
      expect(app.public.hostname).toBe(second);
      const attrs = await attributes(shop.stage, "Shop");
      expect(attrs.publicHostname).toBe(second);
      expect(attrs.publicUrl).toBe(`https://${second}`);
    },
    DEPLOY_TIMEOUT,
  );

  test(
    "ask for organismd's default hostname",
    async () => {
      shop.write("alchemy.run.ts", source(`public: {}`));
      expect(await plansUpdate()).toBe(true);
      expectSuccess("alchemy deploy", await shop.deploy());
      const app = await view();
      expect(app.public).toBeDefined();
      // organismd reports the effective hostname once it serves public
      // endpoints; until then it echoes only the App's own setting.
      expect([undefined, `${name}.${DOMAIN}`]).toContain(app.public.hostname);
      const attrs = await attributes(shop.stage, "Shop");
      expect(attrs.publicHostname).toBe(app.public.hostname);
    },
    DEPLOY_TIMEOUT,
  );

  test(
    "clear when removed",
    async () => {
      shop.write("alchemy.run.ts", source(""));
      expect(await plansUpdate()).toBe(true);
      expectSuccess("alchemy deploy", await shop.deploy());
      const app = await view();
      expect(app.name).toBe(name);
      expect(app.nodes.map((node: any) => node.pid)).toEqual(pids);
      expect(app.public).toBeUndefined();
      const attrs = await attributes(shop.stage, "Shop");
      expect(attrs.public).toBeUndefined();
      expect(attrs.publicHostname).toBeUndefined();
      expect(attrs.publicUrl).toBeUndefined();
    },
    DEPLOY_TIMEOUT,
  );

  test(
    "refuse a hostname that isn't a DNS name at plan time",
    async () => {
      shop.write("alchemy.run.ts", source(`public: { hostname: "a_b.${DOMAIN}" }`));
      const run = await shop.plan();
      expect(run.exitCode).not.toBe(0);
      expect(run.output).toContain(`\`public.hostname\`: "a_b.${DOMAIN}" is not a valid DNS name`);
      expect((await view()).public).toBeUndefined();
    },
    DEPLOY_TIMEOUT,
  );
});
