// Two callers sharing a callee are one App with two roots: each root stages
// its Worker, the roots this deploy reconciles meet, and one of them Commits
// the App once for all; a root that fails or is skipped fails the others,
// naming it, rather than leaving them waiting.
import { afterAll, describe, expect, test } from "bun:test";
import {
  DEPLOY_TIMEOUT,
  ORGANISM,
  api,
  attributes,
  commits,
  countingProxy,
  expectSuccess,
  fetchHost,
  keys,
  stack,
} from "./harness.ts";

/**
 * The source of an `alchemy.run.ts` declaring a Worker `Greeter` that the
 * Workers `Api` and `Web` (which sets `organism.nodeEnv`) both bind as
 * `GREETER`, and, with `mailer`, a Worker `Mailer` that only Web binds.
 */
const source = ({ mailer }: { mailer: boolean }) => `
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
    });
    ${
      mailer
        ? `const mailer = yield* Cloudflare.Worker("Mailer", {
      main: "./mailer.js",
      compatibility: { date: "2026-09-01" },
    });`
        : ""
    }
    const api = yield* Cloudflare.Worker("Api", {
      main: "./api.js",
      compatibility: { date: "2026-09-01" },
      env: { GREETER: greeter },
    });
    const web = yield* Cloudflare.Worker("Web", {
      main: "./web.js",
      compatibility: { date: "2026-09-01" },
      // An App-wide setting on a root that need not Commit.
      organism: { nodeEnv: { ORGANISM_TEST: "web" } },
      env: { GREETER: greeter${mailer ? ", MAILER: mailer" : ""} },
    });
    return { api: api.url, web: web.url };
  }),
);
`;

/**
 * A Worker module answering `<label>: ` and what Greeter answers.
 */
const caller = (label: string) => `export default {
  async fetch(request, env) {
    return new Response("${label}: " + (await (await env.GREETER.fetch(request)).text()));
  },
};`;

const greeterSource = (greeting: string) =>
  `export default { fetch() { return new Response("${greeting}"); } };`;

describe("two roots sharing a callee", () => {
  const shop = stack({
    "alchemy.run.ts": source({ mailer: false }),
    "api.js": caller("api"),
    "web.js": caller("web"),
    "greeter.js": greeterSource("hello"),
    "mailer.js": greeterSource("mail"),
  });
  afterAll(() => shop.dispose(), DEPLOY_TIMEOUT);

  let name = "";
  let web = "";
  const served = async (host: string) => (await fetchHost(name, host)).body;
  const view = async () => (await api("GET", `/apps/${name}`)).body;
  const artifactOf = async (script: string) =>
    (await view()).workers.find((worker: any) => worker.script === script)?.artifact;
  /**
   * Deploys the stack through a proxy counting its Commits, refusing the
   * Artifacts `refuse` picks by their body.
   */
  const deployCounting = async (refuse?: (body: string) => boolean) => {
    const proxy = countingProxy(
      (method, pathname, body) =>
        method === "POST" && pathname === "/artifacts" && (refuse?.(body) ?? false),
    );
    try {
      const run = await shop.deploy(proxy.env);
      return { run, commits: proxy.count(commits) };
    } finally {
      proxy.stop();
    }
  };

  test(
    "deploys both roots and the callee as one App with one Commit, named after the first root",
    async () => {
      const { run, commits } = await deployCounting();
      expectSuccess("alchemy deploy", run);
      expect(commits).toBe(1);
      name = (await attributes(shop.stage, "Api")).workerName;
      web = (await attributes(shop.stage, "Web")).workerName;
      const greeter = (await attributes(shop.stage, "Greeter")).workerName;
      expect((await api("GET", `/apps/${web}`)).status).toBe(404);
      expect((await api("GET", `/apps/${greeter}`)).status).toBe(404);
      const app = await view();
      expect(app.defaultScript).toBe(name);
      expect(app.env).toEqual({ ORGANISM_TEST: "web" });
      expect(app.workers.map((worker: any) => worker.script)).toEqual([greeter, name, web]);
      // Both roots record the App.
      expect((await attributes(shop.stage, "Web")).organism.app).toBe(name);
      expect(await served(`${web}.fake-tailnet.ts.net`)).toBe("web: hello");
      expect(await served("elsewhere.example")).toBe("api: hello");
    },
    DEPLOY_TIMEOUT,
  );

  test(
    "plans no change when nothing changed",
    async () => {
      const plan = await shop.plan();
      expectSuccess("alchemy plan", plan);
      expect(plan.output).toContain("Plan: no changes");
    },
    DEPLOY_TIMEOUT,
  );

  test(
    "Commits once when only one root changed, keeping the other's Artifact",
    async () => {
      const api = await artifactOf(name);
      shop.write("web.js", caller("site"));
      const plan = await shop.plan();
      expectSuccess("alchemy plan", plan);
      expect(plan.output).toContain("[Web] update");
      expect(plan.output).not.toContain("[Api] update");
      const { run, commits } = await deployCounting();
      expectSuccess("alchemy deploy", run);
      expect(commits).toBe(1);
      expect(await artifactOf(name)).toBe(api);
      expect(await served(`${web}.fake-tailnet.ts.net`)).toBe("site: hello");
      expect(await served("elsewhere.example")).toBe("api: hello");
    },
    DEPLOY_TIMEOUT,
  );

  test(
    "Commits once when only the shared callee changed",
    async () => {
      shop.write("greeter.js", greeterSource("howdy"));
      const { run, commits } = await deployCounting();
      expectSuccess("alchemy deploy", run);
      expect(commits).toBe(1);
      expect(await served(`${web}.fake-tailnet.ts.net`)).toBe("site: howdy");
      expect(await served("elsewhere.example")).toBe("api: howdy");
    },
    DEPLOY_TIMEOUT,
  );

  test(
    "fails the other root, naming it, when a root fails, and Commits nothing",
    async () => {
      shop.write("greeter.js", greeterSource("hi"));
      shop.write("web.js", caller("unstageable"));
      const { run, commits } = await deployCounting((body) => body.includes("unstageable"));
      expect(run.exitCode).not.toBe(0);
      expect(run.output).toContain("Worker Web of its App failed to deploy");
      expect(commits).toBe(0);
      expect(await served("elsewhere.example")).toBe("api: howdy");
    },
    DEPLOY_TIMEOUT,
  );

  test(
    "fails the other root, naming the root left waiting, when a Worker only one root binds fails",
    async () => {
      shop.write("alchemy.run.ts", source({ mailer: true }));
      shop.write("web.js", caller("site"));
      shop.write("mailer.js", greeterSource("unstageable"));
      const { run, commits } = await deployCounting((body) => body.includes("unstageable"));
      expect(run.exitCode).not.toBe(0);
      expect(run.output).toContain("Worker Mailer of its App failed to deploy before its root Web");
      expect(commits).toBe(0);
    },
    DEPLOY_TIMEOUT,
  );

  test(
    "deploys again once every root stages",
    async () => {
      shop.write("mailer.js", greeterSource("mail"));
      const { run, commits } = await deployCounting();
      expectSuccess("alchemy deploy", run);
      expect(commits).toBe(1);
      expect(await served(`${web}.fake-tailnet.ts.net`)).toBe("site: hi");
      expect(await served("elsewhere.example")).toBe("api: hi");
    },
    DEPLOY_TIMEOUT,
  );

  test(
    "destroy deletes the App and its Prefix",
    async () => {
      expectSuccess("alchemy destroy", await shop.destroy());
      expect((await api("GET", `/apps/${name}`)).status).toBe(404);
      expect(await keys(name)).toBeEmpty();
    },
    DEPLOY_TIMEOUT,
  );
});

/**
 * The source of an `alchemy.run.ts` whose Worker `Greeter` two roots share:
 * `Api` binds it by its `workerName`, and `Web` by `service`. With `tagged`,
 * Greeter reads Web's `workerId`, so Web can't wait on it.
 */
const readBack = (service: string, tagged: boolean) => `
import * as Alchemy from "alchemy";
import * as Cloudflare from "@alchemy.run/cloudflare";
import * as Effect from "effect/Effect";
import * as Organism from ${JSON.stringify(ORGANISM)};

export default Alchemy.Stack(
  "OrganismTest",
  { providers: Organism.providers(), state: Organism.state() },
  Effect.gen(function* () {
    const at = { compatibility: { date: "2026-09-01" } };
    const web = yield* Cloudflare.Worker("Web", { main: "./web.js", ...at });
    const greeter = yield* Cloudflare.Worker("Greeter", {
      name: "read-back",
      main: "./greeter.js",
      ${tagged ? "tags: [web.workerId]," : ""}
      ...at,
    });
    const api = yield* Cloudflare.Worker("Api", { main: "./api.js", ...at });
    const bind = (service: unknown) =>
      ({ bindings: [{ type: "service", name: "GREETER", service }] }) as never;
    yield* api.bind("Greeter", bind(greeter.workerName));
    yield* web.bind("Greeter", bind(${service}));
  }),
);
`;

// A literal orders nothing, so Greeter can only start to read a deployed Web.
for (const [how, service, reads] of [
  ["its workerId", "greeter.workerId", [true]],
  ["a literal, once deployed", '"read-back"', [false, true]],
] as const) {
  describe(`a callee that reads the workerId of a root binding it by ${how}`, () => {
    const shop = stack({
      "alchemy.run.ts": "",
      "api.js": caller("api"),
      "web.js": caller("web"),
      "greeter.js": greeterSource("hello"),
    });
    afterAll(() => shop.dispose(), DEPLOY_TIMEOUT);

    test(
      "is served by both roots after each change, with one Commit",
      async () => {
        for (const tagged of reads) {
          shop.write("alchemy.run.ts", readBack(service, tagged));
          expectSuccess("alchemy deploy", await shop.deploy());
        }
        shop.write("greeter.js", greeterSource("howdy"));
        const proxy = countingProxy(() => false);
        try {
          expectSuccess("alchemy deploy", await shop.deploy(proxy.env));
          expect(proxy.count(commits)).toBe(1);
        } finally {
          proxy.stop();
        }
        const name = (await attributes(shop.stage, "Api")).workerName;
        const web = (await attributes(shop.stage, "Web")).workerName;
        const served = async (host: string) => (await fetchHost(name, host)).body;
        expect(await served(`${web}.fake-tailnet.ts.net`)).toBe("web: howdy");
        expect(await served("elsewhere.example")).toBe("api: howdy");
        expectSuccess("alchemy destroy", await shop.destroy());
      },
      DEPLOY_TIMEOUT,
    );
  });
}
