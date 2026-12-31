// An App someone else owns moves to the Workers that take it over with
// `--adopt`, keeping its Prefix, its data and its Durable Objects: how a
// stack moves off the removed `Organism.App`. Another stack deploys the App
// first, as `Organism.App` did, with the Worker it served under the App's
// name and the Worker that one binds under its own script; this stack, whose
// state holds the `Organism.App` row and the primary's generated Worker name
// a genuine 0.2.1 deploy recorded, pins its Workers to the actual deployed
// names and deploys.
import { afterAll, describe, expect, test } from "bun:test";
import {
  api,
  DEPLOY_TIMEOUT,
  expectSuccess,
  fetchApp,
  keys,
  ORGANISM,
  stack,
  unique,
} from "./harness.ts";

/**
 * The source of an `alchemy.run.ts` of the stack `stackName` whose Worker
 * `Api`, pinned to `name`, binds a KV namespace, hosts a Durable Object and
 * binds the Worker `Greeter`, which reads the same namespace and hosts a
 * Durable Object of its own. The namespace and `Greeter` are pinned too, so
 * both stacks name them alike.
 */
const source = (stackName: string, name: string) => `
import * as Alchemy from "alchemy";
import * as Cloudflare from "@alchemy.run/cloudflare";
import * as Effect from "effect/Effect";
import * as Organism from ${JSON.stringify(ORGANISM)};

export default Alchemy.Stack(
  ${JSON.stringify(stackName)},
  { providers: Organism.providers(), state: Organism.state() },
  Effect.gen(function* () {
    const cache = yield* Cloudflare.KV.Namespace("Cache", { title: ${JSON.stringify(`${name}-cache`)} });
    const greeter = yield* Cloudflare.Worker("Greeter", {
      main: "./greeter.js",
      compatibility: { date: "2026-09-01" },
      name: ${JSON.stringify(`${name}-greeter`)},
      env: { CACHE: cache, VISITS: Cloudflare.DurableObject("Visits") },
    });
    const worker = yield* Cloudflare.Worker("Api", {
      main: "./worker.js",
      compatibility: { date: "2026-09-01" },
      name: ${JSON.stringify(name)},
      env: { CACHE: cache, COUNTER: Cloudflare.DurableObject("Counter"), GREETER: greeter },
    });
    return { url: worker.url };
  }),
);
`;

const worker = `
import { DurableObject } from "cloudflare:workers";

export class Counter extends DurableObject {
  async increment() {
    const count = ((await this.ctx.storage.get("count")) ?? 0) + 1;
    await this.ctx.storage.put("count", count);
    return count;
  }
}

export default {
  async fetch(request, env) {
    switch (new URL(request.url).pathname) {
      case "/put":
        await env.CACHE.put("greeting", "kept");
        return new Response("put");
      case "/get":
        return new Response((await env.CACHE.get("greeting")) ?? "missing");
      case "/count": {
        const counter = env.COUNTER.get(env.COUNTER.idFromName("shared"));
        return new Response(\`count \${await counter.increment()}\`);
      }
      case "/greet":
        return env.GREETER.fetch(request);
    }
    return new Response("not found", { status: 404 });
  },
};
`;

const greeter = `
import { DurableObject } from "cloudflare:workers";

export class Visits extends DurableObject {
  async visit() {
    const visits = ((await this.ctx.storage.get("visits")) ?? 0) + 1;
    await this.ctx.storage.put("visits", visits);
    return visits;
  }
}

export default {
  async fetch(request, env) {
    const visits = await env.VISITS.get(env.VISITS.idFromName("shared")).visit();
    return new Response(\`\${await env.CACHE.get("greeting")} \${visits}\`);
  },
};
`;

/**
 * Writes the row a deploy of `Organism.App("Shop", …)` left for App `name`
 * into the test stack's state in `stage`, shaped like the stack's other
 * rows, under a Stack lease of its own.
 */
const writeLegacyRow = async (
  stage: string,
  like: Record<string, unknown>,
  name: string,
  primary: Record<string, any> & { fqn: string },
  member: Record<string, any> & { fqn: string },
) => {
  const stageRoute = `/state/stacks/OrganismTest/stages/${stage}`;
  const lease = await api("POST", `${stageRoute}/lease`, { holder: "the test" });
  expect(lease.status).toBe(201);
  const leased = { "Organism-Stack-Lease": lease.body.token };
  try {
    // The old daemon aliased the primary's actual script to the App name,
    // but provider 0.2.1 recorded a generated script/namespace identifier.
    const recordedName = `${name}-generated-api`;
    const oldAttributes = (record: Record<string, any>, script: string) => ({
      ...record.attr,
      workerId: script,
      workerName: script,
      url: "",
      organism: undefined,
      durableObjectNamespaces: Object.fromEntries(
        Object.keys(record.attr.durableObjectNamespaces ?? {}).map((className) => [
          className,
          `${script}:${className}`,
        ]),
      ),
    });
    const oldPrimary = {
      ...primary,
      props: { ...primary.props, name: undefined },
      attr: oldAttributes(primary, recordedName),
      status: "created",
    };
    const oldMember = {
      ...member,
      attr: oldAttributes(member, member.attr.workerName),
      status: "created",
    };
    for (const worker of [oldPrimary, oldMember]) {
      const written = await api("PUT", `${stageRoute}/resources/${worker.fqn}`, worker, leased);
      expect(written.status).toBe(200);
    }
    const row = {
      ...like,
      resourceType: "Organism.App",
      fqn: "Shop",
      logicalId: "Shop",
      instanceId: "0123456789abcdef",
      status: "created",
      downstream: [],
      bindings: [],
      props: { name, worker: oldPrimary.attr, cohosted: [oldMember.attr] },
      attr: { name },
    };
    const written = await api("PUT", `${stageRoute}/resources/Shop`, row, leased);
    expect(written.status).toBe(200);
  } finally {
    await api("DELETE", `${stageRoute}/lease`, undefined, leased);
  }
};

/**
 * Lists the App's Prefix keys for comparison across a Roll. A Node registration
 * ends with its Node, and workerd can replace an actor's log segments with a
 * snapshot on handoff. Compare those data files by actor instead of generation;
 * every other key (including each actor's ownership record) must stay put.
 */
const prefixEntries = async (name: string): Promise<string[]> => {
  const entries = new Set<string>();
  for (const key of await keys(name)) {
    const relative = key.slice(name.length + 1);
    if (/^v1\/nodes\/[0-9a-f]{32}\.(json|probe)$/.test(relative)) continue;
    const actor = /^(v1\/do\/[^/]+\/[0-9a-f]{64}\/)(?:log|snapshot)\//.exec(relative);
    entries.add(actor?.[1] ?? relative);
  }
  return [...entries];
};

describe("an App another owner deployed, as `Organism.App` did", () => {
  const stage = unique("t");
  const name = unique("adopt").replace(/[^a-z0-9]+/g, "-");
  const files = { "worker.js": worker, "greeter.js": greeter };
  const legacy = stack({ "alchemy.run.ts": source("OrganismLegacy", name), ...files }, stage);
  const shop = stack({ "alchemy.run.ts": source("OrganismTest", name), ...files }, stage);
  afterAll(async () => {
    await shop.dispose();
    // The App went with the stack that took it over, so this stack's destroy
    // finds it gone.
    await legacy.dispose();
  }, DEPLOY_TIMEOUT * 2);

  let owner = "";
  let prefix: string[] = [];

  test(
    "deploys with KV data and a Durable Object on each Worker",
    async () => {
      expectSuccess("alchemy deploy", await legacy.deploy());
      const view = (await api("GET", `/apps/${name}`)).body;
      owner = view.owner;
      expect(owner).toStartWith(`alchemy:OrganismLegacy/${stage}/Api/`);
      expect(await fetchApp(name, "/put")).toEqual({ status: 200, body: "put" });
      expect(await fetchApp(name, "/count")).toEqual({ status: 200, body: "count 1" });
      expect(await fetchApp(name, "/greet")).toEqual({ status: 200, body: "kept 1" });
      prefix = await prefixEntries(name);
      expect(prefix).not.toBeEmpty();
      const like = (
        await api("GET", `/state/stacks/OrganismLegacy/stages/${stage}/resources/Cache`)
      ).body;
      const primary = (
        await api("GET", `/state/stacks/OrganismLegacy/stages/${stage}/resources/Api`)
      ).body;
      const member = (
        await api("GET", `/state/stacks/OrganismLegacy/stages/${stage}/resources/Greeter`)
      ).body;
      await writeLegacyRow(stage, like, name, primary, member);
    },
    DEPLOY_TIMEOUT,
  );

  test(
    "is not taken over by a Worker pinned to its name without --adopt",
    async () => {
      const run = await shop.deploy();
      expect(run.exitCode).not.toBe(0);
      expect(run.output).toContain(`App ${name}`);
      expect(run.output).toContain("--adopt");
      const view = (await api("GET", `/apps/${name}`)).body;
      expect(view.owner).toBe(owner);
      expect(await fetchApp(name, "/get")).toEqual({ status: 200, body: "kept" });
    },
    DEPLOY_TIMEOUT,
  );

  test(
    "moves to that Worker with --adopt, keeping its Prefix, data and Durable Objects",
    async () => {
      expectSuccess("alchemy deploy --adopt", await shop.deploy(undefined, "--adopt"));
      const view = (await api("GET", `/apps/${name}`)).body;
      expect(view.owner).toStartWith(`alchemy:OrganismTest/${stage}/Api/`);
      expect(view.previousOwner).toBe(owner);
      expect(await fetchApp(name, "/get")).toEqual({ status: 200, body: "kept" });
      expect(await fetchApp(name, "/count")).toEqual({ status: 200, body: "count 2" });
      expect(await fetchApp(name, "/greet")).toEqual({ status: 200, body: "kept 2" });
      expect(await prefixEntries(name)).toEqual(expect.arrayContaining(prefix));
      const primary = (await api("GET", `/state/stacks/OrganismTest/stages/${stage}/resources/Api`))
        .body;
      expect(primary.attr.workerName).toBe(name);
      expect(primary.attr.organism.app).toBe(name);
      expect(primary.attr.organism.primary).toBe(true);
      // The `Organism.App` row is gone, and its App stayed.
      expect(
        (await api("GET", `/state/stacks/OrganismTest/stages/${stage}/resources/Shop`)).body,
      ).toBeNull();

      const plan = await shop.plan();
      expectSuccess("alchemy plan", plan);
      expect(plan.output).toContain("Plan: no changes");
    },
    DEPLOY_TIMEOUT,
  );

  test(
    "is deleted with its Prefix when the Worker is destroyed",
    async () => {
      expectSuccess("alchemy destroy", await shop.destroy());
      expect((await api("GET", `/apps/${name}`)).status).toBe(404);
      expect(await keys(name)).toBeEmpty();
    },
    DEPLOY_TIMEOUT,
  );
});
