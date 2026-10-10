import { afterAll, describe, expect, test } from "bun:test";
import { request } from "node:http";
import {
  appFor,
  attributes,
  DEPLOY_TIMEOUT,
  expectSuccess,
  fixture,
  nodeAddress,
  ORGANISM,
  pollUntil,
  serve,
  stack,
  tailscaleService,
  unique,
} from "./harness.ts";

/**
 * A stack declaring `body`, then an App serving the Primary Worker
 * `primary`; its Co-hosted Workers come from what that Worker binds.
 */
const appSource = (options: {
  imports?: string;
  body?: string;
  primary: string;
  appProps?: string;
}) => `
import * as Alchemy from "alchemy";
import * as Cloudflare from "alchemy/Cloudflare";
import * as Effect from "effect/Effect";
import * as Organism from ${JSON.stringify(ORGANISM)};
${options.imports ?? ""}

export default Alchemy.Stack(
  "OrganismTest",
  { providers: Organism.providers(), state: Organism.state() },
  Effect.gen(function* () {
    ${options.body ?? ""}
    const app = yield* Organism.App("Shop", { worker: ${options.primary}, ${options.appProps ?? ""} });
    return { name: app.name };
  }),
);
`;

/**
 * The Primary Worker's Artifact the App `stage` records.
 */
const primaryArtifact = async (stage: string) =>
  ((await appFor(stage)) as { artifact?: string } | undefined)?.artifact;

describe("an Effect-native Worker binding a Co-hosted Worker through bindWorker", () => {
  const shop = stack({
    "alchemy.run.ts": appSource({ imports: 'import Api from "./api.ts";', primary: "yield* Api" }),
    "api.ts": fixture("cohosted-api.ts"),
    "greeter.ts": fixture("cohosted-greeter.ts"),
  });
  afterAll(() => shop.dispose(), DEPLOY_TIMEOUT);

  test(
    "answers an RPC call and a fetch call, and follows a change to the Co-hosted Worker",
    async () => {
      expectSuccess("alchemy deploy", await shop.deploy());
      expect(await serve(shop.stage, "/rpc")).toEqual({ status: 200, body: "hello, api" });
      expect(await serve(shop.stage, "/fetch")).toEqual({
        status: 200,
        body: "hello over fetch",
      });

      shop.write(
        "greeter.ts",
        fixture("cohosted-greeter.ts").replace('GREETING = "hello"', 'GREETING = "howdy"'),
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
      primary: "worker",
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
    "reach the named entrypoint, see one dataset, and follow a change to the Co-hosted Worker alone",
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
      const before = await primaryArtifact(shop.stage);

      shop.write("greeter.js", greeter("howdy"));
      expectSuccess("alchemy deploy", await shop.deploy());
      expect(await serve(shop.stage, "/")).toEqual({
        status: 200,
        body: "howdy, api: from api",
      });
      // Only the Co-hosted Worker changed, so the Primary Worker's Artifact
      // is the one the App already recorded.
      expect(await primaryArtifact(shop.stage)).toBe(before);
    },
    DEPLOY_TIMEOUT,
  );
});

test(
  "warns when a Co-hosted Worker's data resource is also bound from another App",
  async () => {
    const shared = stack({
      "alchemy.run.ts": `
import * as Alchemy from "alchemy";
import * as Cloudflare from "alchemy/Cloudflare";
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
    const api = yield* Cloudflare.Worker("Api", { main: "./worker.js", compatibility, env: { GREETER: greeter } });
    const admin = yield* Cloudflare.Worker("Admin", { main: "./worker.js", compatibility });
    yield* admin.bind("Cache", kv);
    yield* Organism.App("Shop", { worker: api });
    yield* Organism.App("Back", { worker: admin });
  }),
);
`,
      "worker.js": "export default { fetch() { return new Response('x'); } };",
    });
    try {
      const run = await shared.plan();
      expectSuccess("alchemy plan", run);
      expect(run.output).toContain(
        "Organism: KV namespace Cache is bound from more than one App (Back, Shop)",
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
        primary: "worker",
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
      primary: "worker",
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
    "fires it on the Co-hosted Worker and the Primary Worker through the router",
    async () => {
      expectSuccess("alchemy deploy", await shop.deploy());
      const attrs = await attributes(shop.stage, "Shop");
      expect(attrs.router?.artifact).toEqual(attrs.artifacts.at(-1));
      // celld fires a `* * * * *` cron at the top of each minute.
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
  "refuses a Worker exporting the reserved scheduled entrypoint's name at plan time",
  async () => {
    const refused = stack({
      "alchemy.run.ts": appSource({
        body: `const worker = yield* Cloudflare.Worker("Api", {
      main: "./api.js",
      compatibility: { date: "2026-09-01" },
    });`,
        primary: "worker",
      }),
      "api.js": `
import { WorkerEntrypoint } from "cloudflare:workers";
export class __OrganismScheduled extends WorkerEntrypoint {}
export default { fetch() { return new Response("x"); } };
`,
    });
    try {
      const run = await refused.plan();
      expect(run.exitCode).not.toBe(0);
      expect(run.output).toContain(
        "Worker Api exports __OrganismScheduled, a name organism reserves",
      );
      expect(await appFor(refused.stage)).toBeUndefined();
    } finally {
      await refused.dispose();
    }
  },
  DEPLOY_TIMEOUT,
);

/**
 * Sends `GET /` to the App `name`'s Node with the Host `host`, as Tailscale
 * Serve does for a request to one of its services.
 */
const fetchAs = async (name: string, host: string) => {
  const [hostname, port] = (await nodeAddress(name)).split(":");
  return new Promise<string>((resolve, reject) => {
    request({ hostname, port, path: "/", headers: { host } }, (response) => {
      let body = "";
      response.on("data", (chunk) => (body += chunk));
      response.on("end", () => resolve(body));
    })
      .on("error", reject)
      .end();
  });
};

describe("an App whose Co-hosted Worker has a Worker Service", () => {
  // Service names are unique across the Organism, which other tests share.
  const label = unique("greeter").replaceAll(/[^a-z0-9-]/g, "-");
  const other = unique("front").replaceAll(/[^a-z0-9-]/g, "-");
  const source = (appProps: string) =>
    appSource({
      body: `const greeter = yield* Cloudflare.Worker("Greeter", {
      main: "./greeter.js",
      compatibility: { date: "2026-09-01" },
    });
    const worker = yield* Cloudflare.Worker("Api", {
      main: "./api.js",
      compatibility: { date: "2026-09-01" },
      env: { GREETER: greeter },
    });`,
      primary: "worker",
      appProps,
    });
  const shop = stack({
    "alchemy.run.ts": source(`workerServices: { ${JSON.stringify(label)}: greeter }`),
    "api.js": `export default { fetch(request) { return new Response("api " + request.headers.get("Host")); } };`,
    "greeter.js": `export default { fetch(request) { return new Response("greeter " + request.headers.get("Host")); } };`,
  });
  afterAll(() => shop.dispose(), DEPLOY_TIMEOUT);

  test(
    "routes each Service name to its own Worker through the router",
    async () => {
      expectSuccess("alchemy deploy", await shop.deploy());
      const app = await appFor(shop.stage);
      const name = app!.name;
      expect(await fetchAs(name, `${label}.fake-tailnet.ts.net`)).toBe(
        `greeter ${label}.fake-tailnet.ts.net`,
      );
      expect(await fetchAs(name, `${name}.fake-tailnet.ts.net`)).toBe(
        `api ${name}.fake-tailnet.ts.net`,
      );
      expect((await tailscaleService(`svc:${label}`))?.comment).toContain(
        `App ${name}, Worker Service ${label}`,
      );
      const attrs = await pollUntil(
        () => attributes(shop.stage, "Shop"),
        (attrs) => attrs !== undefined,
        { timeoutMs: 10_000, intervalMs: 250 },
      );
      expect(attrs.workerServices).toEqual([label]);
      expect(attrs.router?.artifact).toEqual(attrs.artifacts.at(-1));
      expect(attrs.tailscale.workerServices.map((service: any) => service.service)).toEqual([
        `svc:${label}`,
      ]);
    },
    DEPLOY_TIMEOUT,
  );

  test(
    "drops a Service name before the Commit and adds one after it",
    async () => {
      shop.write("alchemy.run.ts", source(`workerServices: { ${JSON.stringify(other)}: worker }`));
      expectSuccess("alchemy deploy", await shop.deploy());
      const name = (await appFor(shop.stage))!.name;
      expect(await fetchAs(name, `${other}.fake-tailnet.ts.net`)).toBe(
        `api ${other}.fake-tailnet.ts.net`,
      );
      // The dropped name reaches the Primary Worker, as any other Host does.
      expect(await fetchAs(name, `${label}.fake-tailnet.ts.net`)).toBe(
        `api ${label}.fake-tailnet.ts.net`,
      );
      const attrs = await attributes(shop.stage, "Shop");
      expect(attrs.workerServices).toEqual([other]);
      expect(attrs.tailscale.workerServices.map((service: any) => service.service)).toEqual([
        `svc:${other}`,
      ]);
    },
    DEPLOY_TIMEOUT,
  );
});
