import { afterAll, describe, expect, test } from "bun:test";
import {
  api,
  appFor,
  attributes,
  expectSuccess,
  ingress,
  putTailscaleService,
  stack,
  stackSource,
  tailscaleService,
  unique,
  workerSource,
} from "./harness.ts";

// A deploy starts Nodes and waits for every one to serve the new Version.
const DEPLOY_TIMEOUT = 240_000;
// The daemon's default service tags.
const DEFAULT_TAGS = ["tag:organism-svc"];
// The fake tailscaled's MagicDNS suffix.
const SUFFIX = "fake-tailnet.ts.net";

/**
 * Waits until the App's service is defined with `tags`, returning them.
 */
const serviceTags = async (name: string, tags: string[]) => {
  const deadline = Date.now() + 30_000;
  let seen: unknown;
  while (Date.now() < deadline) {
    seen = (await tailscaleService(`svc:${name}`))?.tags;
    if (JSON.stringify(seen) === JSON.stringify(tags)) {
      return seen;
    }
    await Bun.sleep(250);
  }
  return seen;
};

describe("an App's service tags", () => {
  const host = `${unique("tagged")}.test`;
  const source = (tailscale: string) =>
    stackSource({ appProps: `hosts: [${JSON.stringify(host)}], ${tailscale}` });
  const shop = stack({
    "alchemy.run.ts": source(`tailscale: { tags: ["tag:shop"] }`),
    "worker.ts": workerSource("hello"),
  });
  afterAll(() => shop.dispose(), DEPLOY_TIMEOUT);
  // Whether the plan updates the App in place.
  const plansUpdate = async () => {
    const plan = await shop.plan();
    expectSuccess("alchemy plan", plan);
    return plan.output.includes("[Shop] update") && !plan.output.includes("[Shop] replace");
  };

  let name = "";
  let version: string | null = null;
  let pids: unknown[] = [];

  test(
    "define the App's service on create",
    async () => {
      expectSuccess("alchemy deploy", await shop.deploy());
      const app = await appFor(host);
      name = app!.name;
      version = app!.version;
      pids = (await api("GET", `/apps/${name}`)).body.nodes.map((node: any) => node.pid);
      expect((await api("GET", `/apps/${name}`)).body.tailscale.tags).toEqual(["tag:shop"]);
      expect(await serviceTags(name, ["tag:shop"])).toEqual(["tag:shop"]);
    },
    DEPLOY_TIMEOUT,
  );

  test(
    "change in place, without replacing the App or restarting its Nodes",
    async () => {
      shop.write("alchemy.run.ts", source(`tailscale: { tags: ["tag:shop", "tag:web"] }`));
      expect(await plansUpdate()).toBe(true);
      expectSuccess("alchemy deploy", await shop.deploy());
      const app = (await api("GET", `/apps/${name}`)).body;
      expect(app.name).toBe(name);
      expect(app.version).toBe(version);
      expect(app.nodes.map((node: any) => node.pid)).toEqual(pids);
      expect(app.tailscale.tags).toEqual(["tag:shop", "tag:web"]);
      expect(await serviceTags(name, ["tag:shop", "tag:web"])).toEqual(["tag:shop", "tag:web"]);
    },
    DEPLOY_TIMEOUT,
  );

  test(
    "return to the daemon's default when removed",
    async () => {
      shop.write("alchemy.run.ts", source(""));
      expect(await plansUpdate()).toBe(true);
      expectSuccess("alchemy deploy", await shop.deploy());
      const app = (await api("GET", `/apps/${name}`)).body;
      expect(app.name).toBe(name);
      expect(app.nodes.map((node: any) => node.pid)).toEqual(pids);
      expect(app.tailscale.tags).toBeUndefined();
      expect(await serviceTags(name, DEFAULT_TAGS)).toEqual(DEFAULT_TAGS);
    },
    DEPLOY_TIMEOUT,
  );

  test(
    "refuse a value that isn't a tag at plan time",
    async () => {
      shop.write("alchemy.run.ts", source(`tailscale: { tags: ["shop"] }`));
      const run = await shop.plan();
      expect(run.exitCode).not.toBe(0);
      expect(run.output).toContain('`tailscale.tags`: "shop" is not a tag');
      expect((await api("GET", `/apps/${name}`)).body.tailscale.tags).toBeUndefined();
    },
    DEPLOY_TIMEOUT,
  );
});

describe("an App's service URL and state", () => {
  const name = unique("svc");
  const host = `${name}.test`;
  const serviceUrl = `https://${name}.${SUFFIX}`;
  const source = (hosts: string) =>
    stackSource({ appProps: `name: ${JSON.stringify(name)}, ${hosts}` });
  const shop = stack({ "alchemy.run.ts": source(""), "worker.ts": workerSource("hello") });
  afterAll(async () => {
    await putTailscaleService(`svc:${name}`);
    await shop.dispose();
  }, DEPLOY_TIMEOUT);

  test(
    "give an App without Hosts its service's URL",
    async () => {
      const run = await shop.deploy();
      expectSuccess("alchemy deploy", run);
      const output = await api("GET", `/state/stacks/OrganismTest/stages/${shop.stage}/output`);
      expect(JSON.stringify(output.body)).toContain(serviceUrl);
      const attrs = await attributes(shop.stage, "Shop");
      expect(attrs.hosts).toEqual([]);
      expect(attrs.url).toBe(serviceUrl);
      expect(attrs.urls).toEqual([serviceUrl]);
      // The port the service proxies to, for an external ingress too.
      expect(attrs.port).toBe((await api("GET", `/apps/${name}`)).body.port);
      expect(attrs.tailscale).toEqual({
        service: `svc:${name}`,
        url: serviceUrl,
        state: "serving",
      });
      expect(await ingress(`${name}.${SUFFIX}`)).toEqual({ status: 200, body: "hello" });
    },
    DEPLOY_TIMEOUT,
  );

  test(
    "list the service's URL ahead of the Hosts'",
    async () => {
      shop.write("alchemy.run.ts", source(`hosts: [${JSON.stringify(host)}]`));
      expectSuccess("alchemy deploy", await shop.deploy());
      const attrs = await attributes(shop.stage, "Shop");
      expect(attrs.url).toBe(serviceUrl);
      expect(attrs.urls).toEqual([serviceUrl, `http://${host}`]);
      expect(attrs.tailscale.state).toBe("serving");
    },
    DEPLOY_TIMEOUT,
  );
});

describe("an App whose service someone else owns", () => {
  const name = unique("taken");
  const shop = stack({
    "alchemy.run.ts": stackSource({ appProps: `name: ${JSON.stringify(name)}` }),
    "worker.ts": workerSource("hello"),
  });
  afterAll(async () => {
    await shop.dispose();
    await putTailscaleService(`svc:${name}`);
  }, DEPLOY_TIMEOUT);

  test(
    "deploys, saying the service is in conflict",
    async () => {
      // Someone else has the name; organismd leaves their service alone.
      await putTailscaleService(`svc:${name}`, {
        comment: "someone else's",
        ports: ["tcp:443"],
        tags: ["tag:other"],
      });
      const run = await shop.deploy();
      expectSuccess("alchemy deploy", run);
      expect(run.output).toContain(`Tailscale Service svc:${name} is in conflict`);
      const attrs = await attributes(shop.stage, "Shop");
      expect(attrs.tailscale.state).toBe("conflict");
      expect(attrs.tailscale.error).toBeString();
      expect(attrs.url).toBe(`https://${name}.${SUFFIX}`);
      expect((await tailscaleService(`svc:${name}`)).comment).toBe("someone else's");
    },
    DEPLOY_TIMEOUT,
  );
});
