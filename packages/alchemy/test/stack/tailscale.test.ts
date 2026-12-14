import { afterAll, describe, expect, test } from "bun:test";
import {
  DEPLOY_TIMEOUT,
  api,
  appFor,
  attributes,
  expectSuccess,
  fetchApp,
  pollUntil,
  putTailscaleService,
  stack,
  stackSource,
  tailscaleService,
  unique,
  workerSource,
} from "./harness.ts";

// The daemon's default service tags.
const DEFAULT_TAGS = ["tag:organism-svc"];
// The fake tailscaled's MagicDNS suffix.
const SUFFIX = "fake-tailnet.ts.net";

/**
 * Waits until the Worker's service is defined with `tags`, returning them.
 */
const serviceTags = (name: string, tags: string[]): Promise<unknown> =>
  pollUntil(
    async () => (await tailscaleService(`svc:${name}`))?.tags,
    (seen) => JSON.stringify(seen) === JSON.stringify(tags),
    { timeoutMs: 30_000, intervalMs: 250 },
  );

describe("a Worker's service tags", () => {
  const source = (organism: string) => stackSource({ workerProps: organism });
  const shop = stack({
    "alchemy.run.ts": source(`organism: { tailscale: { tags: ["tag:shop"] } },`),
    "worker.ts": workerSource("hello"),
  });
  afterAll(() => shop.dispose(), DEPLOY_TIMEOUT);
  // Whether the plan updates the Worker in place.
  const plansUpdate = async () => {
    const plan = await shop.plan();
    expectSuccess("alchemy plan", plan);
    return plan.output.includes("[Api] update") && !plan.output.includes("[Api] replace");
  };
  // The tags organismd keeps for the Worker's service: undefined for its
  // default ones.
  const tags = async () =>
    (await api("GET", `/apps/${name}`)).body.workers.map((worker: any) => worker.service?.tags);

  let name = "";
  let generation = -1;
  const expectServing = async (configured: string[] | undefined) => {
    const effective = configured ?? DEFAULT_TAGS;
    expect(await serviceTags(name, effective)).toEqual(effective);
    const { status, body: app } = await api("GET", `/apps/${name}`);
    expect(status).toBe(200);
    expect(app.name).toBe(name);
    expect(app.workers.map((worker: any) => worker.service?.tags)).toEqual([configured]);
    const hostname = `${name}.${SUFFIX}`;
    expect(app.workers[0].service).toMatchObject({
      service: `svc:${name}`,
      url: `https://${hostname}`,
      state: "serving",
    });
    const node = app.instances.find((node: any) => node.publicPort === app.port && node.running);
    expect(node).toMatchObject({ ready: true });
    expect(node.generation).toBeGreaterThan(generation);
    generation = node.generation;
    const proxy = process.env.ORGANISM_TEST_TAILSCALE_PROXY;
    if (!proxy) throw new Error("the Stack harness must supply the fake Serve listener");
    const { port } = await Bun.file(proxy).json();
    const expected = { status: 200, body: "hello", target: `http://127.0.0.1:${app.port}` };
    expect(
      await pollUntil(
        async () => {
          const response = await fetch(`http://127.0.0.1:${port}/`, {
            headers: { host: hostname },
            signal: AbortSignal.timeout(2_000),
          });
          return {
            status: response.status,
            body: await response.text(),
            target: response.headers.get("Fake-Serve-Proxy"),
          };
        },
        (seen) =>
          seen.status === expected.status &&
          seen.body === expected.body &&
          seen.target === expected.target,
        { timeoutMs: 15_000, intervalMs: 250 },
      ),
    ).toEqual(expected);
  };

  test(
    "define the Worker's service on create",
    async () => {
      expectSuccess("alchemy deploy", await shop.deploy());
      name = (await appFor(shop.stage))!.name;
      await expectServing(["tag:shop"]);
    },
    DEPLOY_TIMEOUT,
  );

  test(
    "Roll the App to change the tags without replacing it",
    async () => {
      shop.write(
        "alchemy.run.ts",
        source(`organism: { tailscale: { tags: ["tag:shop", "tag:web"] } },`),
      );
      expect(await plansUpdate()).toBe(true);
      expectSuccess("alchemy deploy", await shop.deploy());
      await expectServing(["tag:shop", "tag:web"]);
    },
    DEPLOY_TIMEOUT,
  );

  test(
    "return to the daemon's default when removed",
    async () => {
      shop.write("alchemy.run.ts", source(""));
      expect(await plansUpdate()).toBe(true);
      expectSuccess("alchemy deploy", await shop.deploy());
      await expectServing(undefined);
    },
    DEPLOY_TIMEOUT,
  );

  test(
    "refuse a value that isn't a tag at plan time",
    async () => {
      shop.write("alchemy.run.ts", source(`organism: { tailscale: { tags: ["shop"] } },`));
      const run = await shop.plan();
      expect(run.exitCode).not.toBe(0);
      expect(run.output).toContain('`organism.tailscale.tags`: "shop" is not a tag');
      expect(await tags()).toEqual([undefined]);
    },
    DEPLOY_TIMEOUT,
  );
});

describe("a Worker's service URL and state", () => {
  const name = unique("svc");
  const serviceUrl = `https://${name}.${SUFFIX}`;
  const shop = stack({
    "alchemy.run.ts": stackSource({ workerProps: `name: ${JSON.stringify(name)},` }),
    "worker.ts": workerSource("hello"),
  });
  afterAll(async () => {
    await putTailscaleService(`svc:${name}`);
    await shop.dispose();
  }, DEPLOY_TIMEOUT);

  test(
    "give the Worker its service's URL",
    async () => {
      const run = await shop.deploy();
      expectSuccess("alchemy deploy", run);
      const output = await api("GET", `/state/stacks/OrganismTest/stages/${shop.stage}/output`);
      expect(JSON.stringify(output.body)).toContain(serviceUrl);
      const attrs = await attributes(shop.stage, "Api");
      const port = (await api("GET", `/apps/${name}`)).body.port;
      expect(attrs.url).toBe(serviceUrl);
      expect(attrs.urls).toEqual([serviceUrl, `http://127.0.0.1:${port}`]);
      // The port the service proxies to, for an external ingress too.
      expect(attrs.organism.port).toBe(port);
      expect(attrs.organism.service).toEqual({
        service: `svc:${name}`,
        url: serviceUrl,
        state: "serving",
      });
      // The fake tailscaled routes nothing, so reach the Node the service
      // proxies to on that port.
      expect(await fetchApp(name)).toEqual({ status: 200, body: "hello" });
    },
    DEPLOY_TIMEOUT,
  );
});

describe("a Worker whose service someone else owns", () => {
  const name = unique("taken");
  const shop = stack({
    "alchemy.run.ts": stackSource({ workerProps: `name: ${JSON.stringify(name)},` }),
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
      const attrs = await attributes(shop.stage, "Api");
      expect(attrs.organism.service.state).toBe("conflict");
      expect(attrs.organism.service.error).toBeString();
      expect(attrs.url).toBe(`https://${name}.${SUFFIX}`);
      expect((await tailscaleService(`svc:${name}`)).comment).toBe("someone else's");
    },
    DEPLOY_TIMEOUT,
  );
});
