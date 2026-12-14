// A D1 database's `migrations` ship with the stack, in the Artifact of each
// Worker binding it, and organismd applies them when it Commits the App
// (ADR 0020), tracked in organismd's own table.
import { afterAll, describe, expect, test } from "bun:test";
import {
  DEPLOY_TIMEOUT,
  ORGANISM,
  appFor,
  expectSuccess,
  keys,
  serve,
  stack,
  stackSource,
} from "./harness.ts";

/**
 * An ordinary Worker reporting the notes its migrations wrote and the
 * migrations organismd recorded, with `tag` in its answer so changing it
 * Commits a new Version.
 */
const notesWorker = (tag: string) => `
export default {
  async fetch(request, env) {
    const notes = await env.DB.prepare("SELECT body FROM notes ORDER BY id").all();
    const applied = await env.DB.prepare("SELECT name FROM d1_migrations ORDER BY id").all();
    return Response.json({
      tag: ${JSON.stringify(tag)},
      notes: notes.results.map((row) => row.body),
      applied: applied.results.map((row) => row.name),
    });
  },
};
`;

const INIT = `CREATE TABLE notes (id INTEGER PRIMARY KEY, body TEXT NOT NULL);
INSERT INTO notes (body) VALUES ('seeded');
`;

const read = async (stage: string) => {
  const { status, body } = await serve(stage, "/");
  expect(status).toBe(200);
  return JSON.parse(body);
};

describe("a Worker binding a D1 database with migrations", () => {
  const notes = stack({
    "alchemy.run.ts": stackSource({
      preamble: `const db = yield* Cloudflare.D1.Database("Db", { migrations: "./migrations" });`,
      workerProps: "env: { DB: db },",
    }),
    "worker.ts": notesWorker("v1"),
    "migrations/0001_init.sql": INIT,
  });
  afterAll(() => notes.dispose(), DEPLOY_TIMEOUT);

  test(
    "applies the schema on deploy",
    async () => {
      expectSuccess("alchemy deploy", await notes.deploy());
      expect(await read(notes.stage)).toEqual({
        tag: "v1",
        notes: ["seeded"],
        applied: ["0001_init.sql"],
      });
    },
    DEPLOY_TIMEOUT,
  );

  test(
    "applies nothing on a redeploy with unchanged migrations",
    async () => {
      expectSuccess("alchemy deploy", await notes.deploy());
      // A new Version Commits the same migrations again.
      notes.write("worker.ts", notesWorker("v2"));
      expectSuccess("alchemy deploy", await notes.deploy());
      expect(await read(notes.stage)).toEqual({
        tag: "v2",
        notes: ["seeded"],
        applied: ["0001_init.sql"],
      });
    },
    DEPLOY_TIMEOUT,
  );

  test(
    "applies only a new migration",
    async () => {
      notes.write("migrations/0002_more.sql", "INSERT INTO notes (body) VALUES ('more');\n");
      expectSuccess("alchemy deploy", await notes.deploy());
      expect(await read(notes.stage)).toEqual({
        tag: "v2",
        notes: ["seeded", "more"],
        applied: ["0001_init.sql", "0002_more.sql"],
      });
    },
    DEPLOY_TIMEOUT,
  );
});

test(
  "refuses at plan time two Workers of one App giving one database different migrations, naming both",
  async () => {
    const conflicting = stack({
      "alchemy.run.ts": `
import * as Alchemy from "alchemy";
import * as Cloudflare from "@alchemy.run/cloudflare";
import * as Effect from "effect/Effect";
import * as Organism from ${JSON.stringify(ORGANISM)};

export default Alchemy.Stack(
  "OrganismTest",
  { providers: Organism.providers(), state: Organism.state() },
  Effect.gen(function* () {
    const helperDb = yield* Cloudflare.D1.Database("HelperDb", { name: "shared", migrations: "./helper-migrations" });
    const apiDb = yield* Cloudflare.D1.Database("ApiDb", { name: "shared", migrations: "./migrations" });
    const helper = yield* Cloudflare.Worker("Helper", {
      main: "./worker.ts",
      compatibility: { date: "2026-09-01" },
      env: { DB: helperDb },
    });
    yield* Cloudflare.Worker("Api", {
      main: "./worker.ts",
      compatibility: { date: "2026-09-01" },
      env: { DB: apiDb, HELPER: helper },
    });
  }),
);
`,
      "worker.ts": notesWorker("conflict"),
      "migrations/0001_init.sql": INIT,
      "helper-migrations/0001_init.sql": "CREATE TABLE other (id INTEGER PRIMARY KEY);\n",
    });
    try {
      const artifacts = await keys("_organism/artifacts");
      const run = await conflicting.plan();
      expect(run.exitCode).not.toBe(0);
      expect(run.output).toContain(
        "App of Worker Api: Workers Helper and Api give D1 database shared different migrations",
      );
      expect(await appFor(conflicting.stage)).toBeUndefined();
      expect(await keys("_organism/artifacts")).toEqual(artifacts);
    } finally {
      await conflicting.dispose();
    }
  },
  DEPLOY_TIMEOUT,
);
