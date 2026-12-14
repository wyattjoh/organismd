// Workers that bind each other share one App, as on Cloudflare they share an
// account: these cover the bindings between them, their shared data and
// their crons. `component.test.ts` covers their grouping and exposure.
import { afterAll, describe, expect, test } from "bun:test";
import {
  appFor,
  attributes,
  DEPLOY_TIMEOUT,
  expectSuccess,
  fixture,
  ORGANISM,
  pollUntil,
  serve,
  stack,
} from "./harness.ts";

/**
 * A stack declaring `body`, then yielding the Worker `root`, whose App holds
 * every Worker it binds.
 */
const appSource = (options: { imports?: string; body?: string; root: string }) => `
import * as Alchemy from "alchemy";
import * as Cloudflare from "@alchemy.run/cloudflare";
import * as Effect from "effect/Effect";
import * as Organism from ${JSON.stringify(ORGANISM)};
${options.imports ?? ""}

export default Alchemy.Stack(
  "OrganismTest",
  { providers: Organism.providers(), state: Organism.state() },
  Effect.gen(function* () {
    ${options.body ?? ""}
    const root = ${options.root};
    return { name: Organism.attributesOf(root).app };
  }),
);
`;

/**
 * The Artifact the Worker `Api` of `stage` records.
 */
const apiArtifact = async (stage: string) => (await attributes(stage, "Api"))?.organism?.artifact;

describe("an Effect-native Worker binding another Worker through bindWorker", () => {
  const shop = stack({
    "alchemy.run.ts": appSource({ imports: 'import Api from "./api.ts";', root: "yield* Api" }),
    "api.ts": fixture("member-api.ts"),
    "greeter.ts": fixture("member-greeter.ts"),
  });
  afterAll(() => shop.dispose(), DEPLOY_TIMEOUT);

  test(
    "answers an RPC call and a fetch call, and follows a change to the bound Worker",
    async () => {
      expectSuccess("alchemy deploy", await shop.deploy());
      expect(await serve(shop.stage, "/rpc")).toEqual({ status: 200, body: "hello, api" });
      expect(await serve(shop.stage, "/fetch")).toEqual({
        status: 200,
        body: "hello over fetch",
      });

      shop.write(
        "greeter.ts",
        fixture("member-greeter.ts").replace('GREETING = "hello"', 'GREETING = "howdy"'),
      );
      expectSuccess("alchemy deploy", await shop.deploy());
      expect(await serve(shop.stage, "/rpc")).toEqual({ status: 200, body: "howdy, api" });
      expect(await serve(shop.stage, "/fetch")).toEqual({
        status: 200,
        body: "howdy over fetch",
      });
    },
    DEPLOY_TIMEOUT,
  );
});

describe("Wrangler-style services between Workers sharing a KV namespace", () => {
  const greeter = (greeting: string) => `
import { WorkerEntrypoint } from "cloudflare:workers";
export class Named extends WorkerEntrypoint {
  async hello(name) {
    return \`${greeting}, \${name}: \${await this.env.CACHE.get("shared")}\`;
  }
}
export default {
  fetch() {
    return new Response(${JSON.stringify(`${greeting} over fetch`)});
  },
};
`;
  const shop = stack({
    "alchemy.run.ts": appSource({
      body: `const cache = yield* Cloudflare.KV.Namespace("Cache");
    const greeter = yield* Cloudflare.Worker("Greeter", {
      main: "./greeter.js",
      compatibility: { date: "2026-09-01" },
      env: { CACHE: cache },
    });
    const worker = yield* Cloudflare.Worker("Api", {
      main: "./api.js",
      compatibility: { date: "2026-09-01" },
      env: { CACHE: cache, GREETER: greeter, NAMED: Cloudflare.WorkerEntrypoint(greeter, "Named") },
    });`,
      root: "worker",
    }),
    "api.js": `
export default {
  async fetch(request, env) {
    if (new URL(request.url).pathname === "/fetch") {
      return env.GREETER.fetch("http://greeter/");
    }
    await env.CACHE.put("shared", "from api");
    return new Response(await env.NAMED.hello("api"));
  },
};
`,
    "greeter.js": greeter("hello"),
  });
  afterAll(() => shop.dispose(), DEPLOY_TIMEOUT);

  test(
    "reach the named entrypoint, see one dataset, and follow a change to the bound Worker alone",
    async () => {
      expectSuccess("alchemy deploy", await shop.deploy());
      // Api writes the key through its binding, and Greeter reads it through
      // its own.
      expect(await serve(shop.stage, "/")).toEqual({
        status: 200,
        body: "hello, api: from api",
      });
      expect(await serve(shop.stage, "/fetch")).toEqual({
        status: 200,
        body: "hello over fetch",
      });
      const before = await apiArtifact(shop.stage);

      shop.write("greeter.js", greeter("howdy"));
      expectSuccess("alchemy deploy", await shop.deploy());
      expect(await serve(shop.stage, "/")).toEqual({
        status: 200,
        body: "howdy, api: from api",
      });
      // Only the bound Worker changed, so Api's Artifact is the one it
      // already recorded.
      expect(await apiArtifact(shop.stage)).toBe(before);
    },
    DEPLOY_TIMEOUT,
  );
});

test(
  "warns when a bound Worker's data resource is also bound from another App",
  async () => {
    const shared = stack({
      "alchemy.run.ts": `
import * as Alchemy from "alchemy";
import * as Cloudflare from "@alchemy.run/cloudflare";
import * as Effect from "effect/Effect";
import * as Organism from ${JSON.stringify(ORGANISM)};

export default Alchemy.Stack(
  "OrganismTest",
  { providers: Organism.providers(), state: Organism.state() },
  Effect.gen(function* () {
    const cache = yield* Cloudflare.KV.Namespace("Cache");
    const compatibility = { date: "2026-09-01" };
    // Bound as the stock binding layers do, under the resource's own id.
    const kv = { bindings: [{ type: "kv_namespace", name: "Cache", namespaceId: cache.namespaceId }] };
    const greeter = yield* Cloudflare.Worker("Greeter", { main: "./worker.js", compatibility });
    yield* greeter.bind("Cache", kv);
    yield* Cloudflare.Worker("Api", { main: "./worker.js", compatibility, env: { GREETER: greeter } });
    const admin = yield* Cloudflare.Worker("Admin", { main: "./worker.js", compatibility });
    yield* admin.bind("Cache", kv);
  }),
);
`,
      "worker.js": "export default { fetch() { return new Response('x'); } };",
    });
    try {
      const run = await shared.plan();
      expectSuccess("alchemy plan", run);
      expect(run.output).toContain(
        "Organism: KV namespace Cache is bound from more than one App (Admin, Api)",
      );
    } finally {
      await shared.dispose();
    }
  },
  DEPLOY_TIMEOUT,
);

test(
  "refuses a service binding to a Worker outside the stack at plan time",
  async () => {
    const refused = stack({
      "alchemy.run.ts": appSource({
        body: `const worker = yield* Cloudflare.Worker("Api", {
      main: "./api.js",
      compatibility: { date: "2026-09-01" },
    });
    yield* worker.bind("Other", { bindings: [{ type: "service", name: "Other", service: "elsewhere" }] });`,
        root: "worker",
      }),
      "api.js": "export default { fetch() { return new Response('x'); } };",
    });
    try {
      const run = await refused.plan();
      expect(run.exitCode).not.toBe(0);
      expect(run.output).toContain(
        'service binding Other reaches "elsewhere", which is no Worker in this stack',
      );
      expect(await appFor(refused.stage)).toBeUndefined();
    } finally {
      await refused.dispose();
    }
  },
  DEPLOY_TIMEOUT,
);

describe("an App whose Workers both declare one cron", () => {
  // Each Worker records the cron it ran in the KV namespace they share.
  const cronWorker = (name: string, fetch = "") => `
export default {
  async scheduled(controller, env) {
    await env.CACHE.put(${JSON.stringify(`cron:${name}`)}, "fired " + controller.cron);
  },
  async fetch(request, env) {
    ${fetch}
    return new Response(${JSON.stringify(name)});
  },
};
`;
  const shop = stack({
    "alchemy.run.ts": appSource({
      body: `const cache = yield* Cloudflare.KV.Namespace("Cache");
    const greeter = yield* Cloudflare.Worker("Greeter", {
      main: "./greeter.js",
      compatibility: { date: "2026-09-01" },
      env: { CACHE: cache },
      crons: ["* * * * *"],
    });
    const worker = yield* Cloudflare.Worker("Api", {
      main: "./api.js",
      compatibility: { date: "2026-09-01" },
      env: { CACHE: cache, GREETER: greeter },
      crons: ["* * * * *"],
    });`,
      root: "worker",
    }),
    "api.js": cronWorker(
      "api",
      `if (new URL(request.url).pathname === "/cron") {
      const [api, greeter] = await Promise.all([env.CACHE.get("cron:api"), env.CACHE.get("cron:greeter")]);
      return new Response(\`api: \${api ?? "pending"}, greeter: \${greeter ?? "pending"}\`);
    }`,
    ),
    "greeter.js": cronWorker("greeter"),
  });
  afterAll(() => shop.dispose(), DEPLOY_TIMEOUT);

  test(
    "fires it on both Workers through the router",
    async () => {
      expectSuccess("alchemy deploy", await shop.deploy());
      // organismd fires a `* * * * *` cron at the top of each minute.
      const expected = "api: fired * * * * *, greeter: fired * * * * *";
      expect(
        await pollUntil(
          async () => (await serve(shop.stage, "/cron")).body,
          (body) => body === expected,
          { timeoutMs: 120_000, intervalMs: 1_000 },
        ),
      ).toBe(expected);
    },
    DEPLOY_TIMEOUT,
  );
});

test(
  "plans and serves a Worker binding the ordinary __OrganismScheduled export",
  async () => {
    const shop = stack({
      "alchemy.run.ts": appSource({
        body: `const greeter = yield* Cloudflare.Worker("Greeter", {
      main: "./greeter.js",
      compatibility: { date: "2026-09-01" },
    });
    const worker = yield* Cloudflare.Worker("Api", {
      main: "./api.js",
      compatibility: { date: "2026-09-01" },
      env: { GREETER: Cloudflare.WorkerEntrypoint(greeter, "__OrganismScheduled") },
    });`,
        root: "worker",
      }),
      "greeter.js": `
import { WorkerEntrypoint } from "cloudflare:workers";
export class __OrganismScheduled extends WorkerEntrypoint {
  fetch() { return new Response("ordinary entrypoint"); }
}
export default { fetch() { return new Response("default entrypoint"); } };
`,
      "api.js": `export default { fetch(request, env) { return env.GREETER.fetch(request); } };`,
    });
    try {
      expectSuccess("alchemy plan", await shop.plan());
      expect(await appFor(shop.stage)).toBeUndefined();
      expectSuccess("alchemy deploy", await shop.deploy());
      expect(await serve(shop.stage)).toEqual({ status: 200, body: "ordinary entrypoint" });
    } finally {
      await shop.dispose();
    }
  },
  DEPLOY_TIMEOUT,
);
