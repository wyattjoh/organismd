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
  let pids: unknown[] = [];

  test(
    "set on create",
    async () => {
      expectSuccess("alchemy deploy", await shop.deploy());
      name = (await appFor(shop.stage))!.name;
      pids = (await api("GET", `/apps/${name}`)).body.nodes.map((node: any) => node.pid);
      expect(await hostnames()).toEqual([[first]]);
      const attrs = await attributes(shop.stage, "Api");
      expect(attrs.url).toBe(`https://${first}`);
      expect(attrs.organism.public).toEqual({ hostnames: [first], urls: [`https://${first}`] });
    },
    DEPLOY_TIMEOUT,
  );

  test(
    "change in place, without replacing the App or restarting its Nodes",
    async () => {
      shop.write("alchemy.run.ts", source(`domain: ${JSON.stringify(second)},`));
      expect(await plansUpdate()).toBe(true);
      expectSuccess("alchemy deploy", await shop.deploy());
      const app = (await api("GET", `/apps/${name}`)).body;
      expect(app.name).toBe(name);
      expect(app.nodes.map((node: any) => node.pid)).toEqual(pids);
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
      expect(app.nodes.map((node: any) => node.pid)).toEqual(pids);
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
