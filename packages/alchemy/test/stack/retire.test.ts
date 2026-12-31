import { afterAll, describe, expect, test } from "bun:test";
import {
  api,
  appFor,
  attributes,
  commits,
  DEPLOY_TIMEOUT,
  expectSuccess,
  fetchApp,
  keys,
  ORGANISM,
  serve,
  stack,
  stackSource,
} from "./harness.ts";

const RETIRED =
  "Organism: Worker Api retires Durable Object class Counter; its objects stay in the App's Prefix";
const READDED = "Organism: Worker Api hosts retired Durable Object class Counter again";

/**
 * A stack whose Worker binds `env`, a Durable Object binding or none.
 */
const source = (env: string) => stackSource({ workerProps: env === "" ? "" : `env: { ${env} },` });

const COUNTER = 'COUNTER: Cloudflare.DurableObject("Counter")';

/**
 * An ordinary Worker counting in its `Counter` Durable Object, exported as
 * `className` too.
 */
const counterWorker = (className = "Counter") => `
import { DurableObject } from "cloudflare:workers";

export class ${className} extends DurableObject {
  async fetch(request) {
    if (new URL(request.url).pathname === "/id") return new Response(this.ctx.id.toString());
    const sql = this.ctx.storage.sql;
    sql.exec("CREATE TABLE IF NOT EXISTS counter (n INTEGER NOT NULL)");
    const next = sql.exec("SELECT count(*) AS n FROM counter").one().n + 1;
    sql.exec("INSERT INTO counter VALUES (?)", next);
    return new Response(\`count \${next}\`);
  }
}

export default {
  fetch(request, env) {
    return (env.COUNTER ?? env.TALLY).getByName("shared").fetch(request);
  },
};
`;

const plainWorker = `
export default {
  fetch() {
    return new Response("no counter");
  },
};
`;

describe("retiring a Durable Object class", () => {
  const shop = stack({ "alchemy.run.ts": source(COUNTER), "worker.ts": counterWorker() });
  afterAll(() => shop.dispose(), DEPLOY_TIMEOUT);

  let name = "";

  test(
    "deploys with a warning naming the class and keeps its objects",
    async () => {
      expectSuccess("alchemy deploy", await shop.deploy());
      name = (await appFor(shop.stage))!.name;
      expect(await serve(shop.stage, "/")).toEqual({ status: 200, body: "count 1" });
      expect(await serve(shop.stage, "/")).toEqual({ status: 200, body: "count 2" });
      const before = (await api("GET", `/apps/${name}`)).body.version;

      shop.write("alchemy.run.ts", source(""));
      shop.write("worker.ts", plainWorker);
      const plan = await shop.plan();
      expectSuccess("alchemy plan", plan);
      expect(plan.output).toContain(RETIRED);
      const deploy = await shop.deploy();
      expectSuccess("alchemy deploy", deploy);
      expect(deploy.output).toContain(RETIRED);
      expect((await api("GET", `/apps/${name}`)).body.version).not.toBe(before);
      // The next test proves the objects stayed, by serving them again.
      expect(await serve(shop.stage, "/")).toEqual({ status: 200, body: "no counter" });
    },
    DEPLOY_TIMEOUT,
  );

  test(
    "serves the same objects again once the class is re-added",
    async () => {
      shop.write("alchemy.run.ts", source(COUNTER));
      shop.write("worker.ts", counterWorker());
      const deploy = await shop.deploy();
      expectSuccess("alchemy deploy", deploy);
      expect(deploy.output).toContain(READDED);
      expect(await serve(shop.stage, "/")).toEqual({ status: 200, body: "count 3" });
    },
    DEPLOY_TIMEOUT,
  );
});

for (const [what, env] of [
  [
    "a new `className` under the same binding",
    'COUNTER: Cloudflare.DurableObject("Counter", { className: "Tally" })',
  ],
  ["`renamedFrom`", 'TALLY: Cloudflare.DurableObject("Tally", { renamedFrom: "Counter" })'],
] as const) {
  test(
    `renames a SQLite class with ${what} and preserves its objects`,
    async () => {
      const shop = stack({ "alchemy.run.ts": source(COUNTER), "worker.ts": counterWorker() });
      try {
        expectSuccess("initial deploy", await shop.deploy());
        const name = (await appFor(shop.stage))!.name;
        const count = async () => (await serve(shop.stage, "/")).body;
        const id = (await serve(shop.stage, "/id")).body;
        expect(id).toMatch(/^[0-9a-f]{64}$/);
        expect(await count()).toBe("count 1");

        shop.write("alchemy.run.ts", source(env));
        shop.write("worker.ts", counterWorker("Tally"));
        const artifacts = await keys("_organism/artifacts");
        expectSuccess("plan rename", await shop.plan());
        expect(await keys("_organism/artifacts")).toEqual(artifacts);
        if (what === "`renamedFrom`") {
          // The first Commit succeeds, but the provider sees no success.
          const proxy = Bun.serve({
            hostname: "127.0.0.1",
            port: 0,
            async fetch(request) {
              const url = new URL(request.url);
              const upstream = await fetch(
                new URL(url.pathname + url.search, process.env.ORGANISM_URL),
                {
                  method: request.method,
                  headers: request.headers,
                  body: request.body,
                },
              );
              return commits(request.method, url.pathname) && upstream.ok
                ? Response.json({ error: "lost Commit response" }, { status: 503 })
                : upstream;
            },
          });
          try {
            const interrupted = await shop.deploy({ ORGANISM_URL: proxy.url.href });
            expect(interrupted.exitCode).not.toBe(0);
            expect(interrupted.output).toContain("lost Commit response");
            expect((await serve(shop.stage, "/id")).body).toBe(id);
          } finally {
            proxy.stop(true);
          }
        }
        expectSuccess("deploy or retry rename", await shop.deploy());
        expect((await serve(shop.stage, "/id")).body).toBe(id);
        expect(await count()).toBe("count 2");

        const committed = (await api("GET", `/apps/${name}`)).body;
        expectSuccess("exact redeploy", await shop.deploy());
        const unchanged = (await api("GET", `/apps/${name}`)).body;
        expect(unchanged.instances[0].generation).toBe(committed.instances[0].generation);
        expect(unchanged.artifact).toBe(committed.artifact);
        shop.write("worker.ts", counterWorker("Tally").replace("count ", "updated count "));
        expectSuccess("rebuild renamed Worker", await shop.deploy());
        expect((await api("GET", `/apps/${name}`)).body.instances[0].generation).toBeGreaterThan(
          committed.instances[0].generation,
        );
        expect(await count()).toBe("updated count 3");
        if (what === "`renamedFrom`") {
          shop.write("alchemy.run.ts", source('TALLY: Cloudflare.DurableObject("Tally")'));
          expectSuccess("drop the acknowledged declaration", await shop.deploy());
          const detached = (await api("GET", `/apps/${name}`)).body;
          shop.write("alchemy.run.ts", source(env));
          const refused = await shop.plan();
          expect(refused.exitCode).not.toBe(0);
          expect(refused.output).toContain("unrecorded source or occupied target");
          expect((await api("GET", `/apps/${name}`)).body.artifact).toBe(detached.artifact);
        }
      } finally {
        await shop.dispose();
      }
    },
    DEPLOY_TIMEOUT,
  );
}

const SOURCE_SCRIPT = "counter-former-host";
const transferStack = (
  from: string | readonly string[] | undefined,
  live = from === undefined,
  includeFormer = true,
  includePrimary = false,
) => `
import * as Alchemy from "alchemy";
import * as Cloudflare from "@alchemy.run/cloudflare";
import * as Effect from "effect/Effect";
import * as Output from "alchemy/Output";
import * as Organism from ${JSON.stringify(ORGANISM)};

export default Alchemy.Stack(
  "OrganismTest",
  { providers: Organism.providers(), state: Organism.state() },
  Effect.gen(function* () {
    const foreign = yield* Cloudflare.Worker(${JSON.stringify(includePrimary ? SOURCE_SCRIPT : "ForeignHost")}, {
      main: "./foreign.js",
      compatibility: { date: "2026-09-01" },
      env: { ${COUNTER} },
    });
    ${
      includeFormer
        ? `const old = yield* Cloudflare.Worker("FormerHost", {
      name: ${JSON.stringify(SOURCE_SCRIPT)},
      main: "./former.js",
      compatibility: { date: "2026-09-01" },
      ${live ? `env: { ${COUNTER} },` : ""}
    });`
        : ""
    }
    const api = yield* Cloudflare.Worker("Api", {
      main: "./api.js",
      compatibility: { date: "2026-09-01" },
      env: { ${includeFormer ? "OLD: old," : ""} ${from === undefined ? "" : `COUNTER: Cloudflare.DurableObject("Counter", { transferredFrom: ${JSON.stringify(from)} })`} },
    });
    ${
      includePrimary
        ? `yield* Cloudflare.Worker("Primary", {
      main: "./primary.js",
      compatibility: { date: "2026-09-01" },
      env: { OLD: api },
    });`
        : ""
    }
    return { url: api.url };
  }),
);
`;
const forwarding = `export default { fetch(request, env) { return env.OLD.fetch(request); } };`;
const transferring = counterWorker().replace(
  "return (env.COUNTER",
  'if (new URL(request.url).pathname === "/former") return env.OLD.fetch(request);\n    return (env.COUNTER',
);

for (const from of ["FormerHost", SOURCE_SCRIPT]) {
  test(
    `transfers SQLite objects from ${from} and keeps the move on a later Roll`,
    async () => {
      const includePrimary = from === "FormerHost";
      const component = (source?: string | readonly string[], live = source === undefined) =>
        transferStack(source, live, true, includePrimary);
      const shop = stack({
        "alchemy.run.ts": component(),
        "primary.js": forwarding,
        "api.js": forwarding,
        "former.js": counterWorker(),
        "foreign.js": counterWorker(),
      });
      try {
        expectSuccess("initial deploy", await shop.deploy());
        const name = (await appFor(shop.stage, includePrimary ? "Primary" : "Api"))!.name;
        const destination = (await attributes(shop.stage, "Api")).workerName;
        const view = async () => (await api("GET", `/apps/${name}`)).body;
        const request = (route?: string) => fetchApp(name, route);
        const id = (await request("/id")).body;
        expect(id).toMatch(/^[0-9a-f]{64}$/);
        expect((await request()).body).toBe("count 1");
        const before = await view();
        const acceptedWorkers = (await api("GET", `/apps/${name}/workers`)).body;
        const artifacts = await keys("_organism/artifacts");

        shop.write("alchemy.run.ts", component(from, true));
        shop.write("api.js", transferring);
        const live = await shop.plan();
        expect(live.exitCode).not.toBe(0);
        expect(live.output).toContain("is still live");
        shop.write("alchemy.run.ts", component("NoSuchHost"));
        const unknown = await shop.plan();
        expect(unknown.exitCode).not.toBe(0);
        expect(unknown.output).toContain("cannot resolve a same-App source");
        if (from === "FormerHost") {
          expect((await appFor(shop.stage, SOURCE_SCRIPT))!.name).not.toBe(name);
          for (const [fixture, reason] of [
            [
              component("NoSuchHost").replace('"NoSuchHost"', "foreign.workerName"),
              "cannot resolve a same-App source",
            ],
            [
              component("NoSuchHost").replace(
                '"NoSuchHost"',
                "old.workerName.pipe(Output.map((name) => name))",
              ),
              "unresolved or invalid move",
            ],
            [
              component(from).replace(
                "transferredFrom:",
                'renamedFrom: "Earlier", transferredFrom:',
              ),
              "conflicting rename or transfer",
            ],
          ]) {
            shop.write("alchemy.run.ts", fixture!);
            const refused = await shop.plan();
            expect(refused.exitCode, `${reason}: ${refused.output}`).not.toBe(0);
            expect(refused.output).toContain(reason!);
          }
        }
        expect(await keys("_organism/artifacts")).toEqual(artifacts);
        expect((await view()).instances[0].generation).toBe(before.instances[0].generation);

        shop.write("alchemy.run.ts", component(from));
        shop.write("former.js", plainWorker);
        expectSuccess("plan transfer", await shop.plan());
        expect(await keys("_organism/artifacts")).toEqual(artifacts);
        expectSuccess("deploy transfer", await shop.deploy());
        expect((await request("/id")).body).toBe(id);
        expect((await request()).body).toBe("count 2");
        const committed = await view();
        const movedArtifact = committed.workers.find(
          (worker: { script: string }) => worker.script === destination,
        ).artifact;
        expectSuccess("exact redeploy", await shop.deploy());
        expect((await view()).instances[0].generation).toBe(committed.instances[0].generation);
        if (includePrimary) {
          // A replacement App could hold the original class under the same
          // script and Stack claim, but its owner and accepted Config differ.
          const proxy = Bun.serve({
            hostname: "127.0.0.1",
            port: 0,
            fetch(request) {
              const { pathname, search } = new URL(request.url);
              if (request.method === "GET" && pathname === `/apps/${name}/workers`) {
                return Response.json({ ...acceptedWorkers, owner: "replacement-app-owner" });
              }
              return fetch(new URL(pathname + search, process.env.ORGANISM_URL), {
                method: request.method,
                headers: request.headers,
                body: request.body,
              });
            },
          });
          try {
            const refused = await shop.plan({ ORGANISM_URL: proxy.url.href });
            expect(refused.exitCode, refused.output).not.toBe(0);
            expect(refused.output).toContain("cannot verify a source in its existing App");
            expect((await view()).instances[0].generation).toBe(committed.instances[0].generation);
          } finally {
            proxy.stop(true);
          }
        }

        shop.write("former.js", plainWorker.replace("no counter", "new former host code"));
        expectSuccess("Roll unrelated member", await shop.deploy());
        const rolled = await view();
        expect(rolled.instances[0].generation).toBeGreaterThan(committed.instances[0].generation);
        expect(
          rolled.workers.find((worker: { script: string }) => worker.script === destination)
            .artifact,
        ).toBe(movedArtifact);
        expect((await request("/former")).body).toBe("new former host code");
        expect((await request("/id")).body).toBe(id);
        expect((await request()).body).toBe("count 3");
        if (from === "FormerHost") {
          shop.write("alchemy.run.ts", component(["FormerHost", "Api"]));
          const ambiguous = await shop.plan();
          expect(ambiguous.exitCode).not.toBe(0);
          expect(ambiguous.output).toContain("cannot resolve a same-App source uniquely");
          expect((await view()).instances[0].generation).toBe(rolled.instances[0].generation);

          shop.write("alchemy.run.ts", transferStack(from, false, false));
          expectSuccess("remove the former host and original primary Worker", await shop.deploy());
          const removed = await view();
          expect(removed.owner).toBe(before.owner);
          expect(removed.defaultScript).toBe(destination);
          expect(removed.workers.map((member: { script: string }) => member.script)).toEqual([
            destination,
          ]);
          expectSuccess(
            "plan after former host and primary Worker State were removed",
            await shop.plan(),
          );
          expectSuccess("repeat unchanged after primary Worker removal", await shop.deploy());
          expect((await view()).instances[0].generation).toBe(removed.instances[0].generation);
          shop.write("api.js", transferring.replace("count ", "updated count "));
          expectSuccess("Roll surviving destination", await shop.deploy());
          expect((await view()).instances[0].generation).toBeGreaterThan(
            removed.instances[0].generation,
          );
          expect((await request("/id")).body).toBe(id);
          expect((await request()).body).toBe("updated count 4");
        }
      } finally {
        await shop.dispose();
      }
    },
    DEPLOY_TIMEOUT,
  );
}
