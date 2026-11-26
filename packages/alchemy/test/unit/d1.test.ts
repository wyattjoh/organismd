import { describe, expect, test } from "bun:test";
import { withD1Migrations } from "../../src/build.ts";
import type { Artifact } from "../../src/client.ts";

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
