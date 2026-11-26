import { afterAll, describe, expect, test } from "bun:test";
import { mkdirSync, mkdtempSync, rmSync, writeFileSync } from "node:fs";
import { tmpdir } from "node:os";
import path from "node:path";
import * as Output from "alchemy/Output";
import * as Effect from "effect/Effect";
import { withD1Migrations } from "../../src/build.ts";
import type { Artifact } from "../../src/client.ts";
import { workerMigrations } from "../../src/d1.ts";

const built = (config: Record<string, unknown>) => {
  const artifact: Artifact = { module: { name: "entry.js", content: "" }, wasm: [], config };
  return { artifact, digest: "unchanged" };
};

const init = { file: "0001_init.sql", content: "CREATE TABLE a (id INTEGER);" };

describe("withD1Migrations", () => {
  test("ships each database's files under a directory of its own, with its table", () => {
    const { artifact, digest } = withD1Migrations(
      built({
        d1_databases: [
          { binding: "DB", database_name: "app-db" },
          { binding: "LOGS", database_name: "logs" },
          { binding: "PLAIN", database_name: "plain" },
        ],
      }),
      new Map([
        ["app-db", { table: undefined, files: [init] }],
        ["logs", { table: "schema_history", files: [init] }],
      ]),
    );
    expect(artifact.config.d1_databases).toEqual([
      { binding: "DB", database_name: "app-db", migrations_dir: "d1/app-db" },
      {
        binding: "LOGS",
        database_name: "logs",
        migrations_dir: "d1/logs",
        migrations_table: "schema_history",
      },
      { binding: "PLAIN", database_name: "plain" },
    ]);
    expect(artifact.d1Migrations).toEqual([
      { name: "d1/app-db/0001_init.sql", content: init.content },
      { name: "d1/logs/0001_init.sql", content: init.content },
    ]);
    expect(digest).not.toBe("unchanged");
  });

  test("gives two bindings of one database one directory, and a name organismd can't take a digest", () => {
    const { artifact } = withD1Migrations(
      built({
        d1_databases: [
          { binding: "A", database_name: "db:main" },
          { binding: "B", database_name: "db:main" },
        ],
      }),
      new Map([["db:main", { table: undefined, files: [init] }]]),
    );
    const [a, b] = artifact.config.d1_databases as { migrations_dir: string }[];
    expect(a!.migrations_dir).toMatch(/^d1\/[0-9a-f]{16}$/);
    expect(b!.migrations_dir).toBe(a!.migrations_dir);
    expect(artifact.d1Migrations).toHaveLength(1);
  });

  test("leaves a Worker without migrations as it was", () => {
    const plain = built({ d1_databases: [{ binding: "DB", database_name: "db" }] });
    expect(withD1Migrations(plain, new Map())).toBe(plain);
  });
});

describe("workerMigrations", () => {
  const root = mkdtempSync(path.join(tmpdir(), "organism-d1-worker-"));
  afterAll(() => rmSync(root, { recursive: true, force: true }));
  const dir = (name: string, files: Record<string, string>) => {
    const at = path.join(root, name);
    mkdirSync(at, { recursive: true });
    for (const [file, content] of Object.entries(files)) {
      writeFileSync(path.join(at, file), content);
    }
    return at;
  };
  const v1 = dir("v1", { "0001_init.sql": "CREATE TABLE a (id INTEGER);" });
  const v2 = dir("v2", { "0001_init.sql": "CREATE TABLE b (id INTEGER);" });
  const resource = (id: string, Props: Record<string, unknown>) => ({
    Type: "Cloudflare.D1Database",
    FQN: id,
    LogicalId: id,
    Props,
  });
  // A value waiting on another resource's output, as the sweep resolves it.
  const upstream = { Type: "Cloudflare.Worker", FQN: "Build", LogicalId: "Build", Props: {} };
  const waiting = () => new Output.PropExpr(Output.of(upstream as any), "outDir");
  /**
   * The migrations Api gets, binding each of `databases` (with the database
   * name it resolves to), given what Alchemy recorded for each.
   */
  const migrationsOf = (
    databases: { db: ReturnType<typeof resource>; binding: string; name: string }[],
    recorded: Record<string, Record<string, unknown>> = {},
  ) => {
    const declared = databases.map(({ db, binding }) => ({
      type: "d1",
      name: binding,
      databaseId: new Output.PropExpr(Output.of(db as any), "databaseId"),
    }));
    const rows = [
      {
        sid: "Api",
        data: {
          bindings: databases.map(({ binding, name }) => ({
            type: "d1",
            name: binding,
            databaseId: name,
          })),
        },
      },
    ];
    const stack = {
      resources: Object.fromEntries(databases.map(({ db }) => [db.FQN, db])),
      bindings: { Api: [{ sid: "Api", data: { bindings: declared } }] },
    };
    return Effect.runPromise(
      workerMigrations(stack, "Api", rows, (db) => Effect.succeed(recorded[db.FQN])).pipe(
        Effect.map((migrations) => Object.fromEntries(migrations)),
        Effect.catch((refusal) => Effect.succeed(refusal)),
      ),
    );
  };

  test("reads migrations whose directory or table waits on another resource from the Database's record", async () => {
    const recorded = { Db: { migrationsDir: v1, migrationsTable: "schema_history" } };
    const expected = {
      shared: {
        table: "schema_history",
        files: [{ file: "0001_init.sql", content: "CREATE TABLE a (id INTEGER);" }],
      },
    };
    for (const migrations of [{ dir: waiting() }, { dir: v1, table: waiting() }, waiting()]) {
      expect(
        await migrationsOf(
          [{ db: resource("Db", { migrations }), binding: "DB", name: "shared" }],
          recorded,
        ),
      ).toEqual(expected);
    }
    // Nothing recorded yet: nothing to ship.
    expect(
      await migrationsOf([
        { db: resource("Db", { migrations: { dir: waiting() } }), binding: "DB", name: "shared" },
      ]),
    ).toEqual({});
  });

  test("refuses two Database resources of one name giving the Worker different migrations", async () => {
    expect(
      await migrationsOf([
        { db: resource("Db", { migrations: v1 }), binding: "DB", name: "shared" },
        { db: resource("Other", { migrations: v2 }), binding: "OTHER", name: "shared" },
      ]),
    ).toContain(
      "binds D1 database shared through two Database resources with different migrations",
    );
    expect(
      await migrationsOf([
        { db: resource("Db", { migrations: v1 }), binding: "DB", name: "shared" },
        { db: resource("Other", { migrations: v1 }), binding: "OTHER", name: "shared" },
      ]),
    ).toMatchObject({ shared: { table: undefined } });
  });

  test("orders files by code point, whatever the host's locale", async () => {
    const mixed = dir("mixed", { "0001_a.sql": "SELECT 1;", "0001_B.sql": "SELECT 2;" });
    const result = (await migrationsOf([
      { db: resource("Db", { migrations: mixed }), binding: "DB", name: "db" },
    ])) as Record<string, { files: { file: string }[] }>;
    expect(result.db!.files.map((file) => file.file)).toEqual(["0001_B.sql", "0001_a.sql"]);
  });
});
