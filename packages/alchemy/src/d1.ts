// D1 migrations shipped with a stack (ADR 0020): a D1 database's
// `migrations` directory is read here and its files carried in the Artifact
// of every Worker binding it, under a `migrations_dir` of the database's
// own, and organismd applies them with `celld d1 migrations apply` once the
// App's Commit serves. celld tracks them in its own table (`d1_migrations`
// unless `migrations.table` names one), never Alchemy's
// `__alchemy_migrations`.
import { createHash } from "node:crypto";
import { readdir, readFile } from "node:fs/promises";
import path from "node:path";
import * as Cloudflare from "@alchemy.run/cloudflare";
import * as Output from "alchemy/Output";
import * as Effect from "effect/Effect";
import { type BindingRow, type Item, itemsOf, UNRESOLVED } from "./bindings.ts";
import type { Artifact } from "./client.ts";
import { type Declared, declaredItemsOf } from "./graph.ts";

/**
 * One migration file: its name in the database's directory and its SQL.
 */
export type MigrationFile = { file: string; content: string };

/**
 * The migrations a D1 database gives the Workers binding it: the table celld
 * tracks them in, when one is named, and its files, in name order.
 */
export type D1Migrations = { table: string | undefined; files: MigrationFile[] };

/**
 * A database's `migrations` prop as a directory and table: a directory, a
 * `{ dir, table }` object, or a Drizzle schema's `{ out }`, as Alchemy's
 * own D1 provider takes it.
 *
 * @param value - The resolved `migrations` prop.
 * @returns The directory and table, or `undefined` when it names none.
 */
export const migrationsInput = (value: unknown): { dir: string; table: unknown } | undefined => {
  if (typeof value === "string") {
    return { dir: value, table: undefined };
  }
  if (typeof value !== "object" || value === null) {
    return undefined;
  }
  const { dir, out, table } = value as { dir?: unknown; out?: unknown; table?: unknown };
  return typeof dir === "string"
    ? { dir, table }
    : typeof out === "string"
      ? { dir: out, table: undefined }
      : undefined;
};

/**
 * Why celld can't track migrations in `table`, or `undefined` when it can:
 * it takes a plain identifier.
 *
 * @param table - The `migrations.table` prop; one that isn't known yet is
 *   skipped.
 * @returns The refusal.
 */
export const tableRefusal = (table: unknown) =>
  table === undefined ||
  table === UNRESOLVED ||
  (typeof table === "string" && /^[A-Za-z_][A-Za-z0-9_]*$/.test(table))
    ? undefined
    : `\`migrations.table\` ${JSON.stringify(table)} is not a plain identifier, which celld takes as its tracking table`;

/**
 * A migration file's name as organismd takes it: letters, digits, `.`, `_`
 * and `-`.
 */
const isFileName = (name: string) => /^[A-Za-z0-9._-]+$/.test(name);

/**
 * Reads the migrations of a database whose `migrations` prop is `value`:
 * the `.sql` files directly inside its directory (relative to the working
 * directory, as Alchemy reads it), each named `NNNN_description.sql` with
 * the numeric prefix celld applies them in. A subdirectory holding `.sql`
 * files, such as drizzle-kit's layout, is refused, as celld refuses it.
 *
 * @param value - The resolved `migrations` prop.
 * @returns An Effect producing the migrations, or failing with the refusal.
 */
export const readMigrations = (value: unknown): Effect.Effect<D1Migrations, string> =>
  Effect.gen(function* () {
    const input = migrationsInput(value);
    if (input === undefined) {
      return { table: undefined, files: [] };
    }
    const refusal = tableRefusal(input.table);
    if (refusal !== undefined) {
      return yield* Effect.fail(refusal);
    }
    const dir = path.resolve(input.dir);
    const read = <A>(what: string, run: () => Promise<A>) =>
      Effect.tryPromise({
        try: run,
        catch: (error) => `\`migrations\`: can't read ${what}: ${String(error)}`,
      });
    const entries = yield* read(input.dir, () => readdir(dir, { withFileTypes: true }));
    const files: MigrationFile[] = [];
    for (const entry of entries.sort((a, b) => a.name.localeCompare(b.name))) {
      const isSql = entry.name.toLowerCase().endsWith(".sql");
      if (entry.isDirectory()) {
        const nested = yield* read(path.join(input.dir, entry.name), () =>
          readdir(path.join(dir, entry.name), { recursive: true }),
        );
        if (nested.some((name) => String(name).toLowerCase().endsWith(".sql"))) {
          return yield* Effect.fail(
            `\`migrations\`: ${path.join(input.dir, entry.name)} holds .sql files, and celld reads migrations only from the directory itself, as NNNN_description.sql files`,
          );
        }
        continue;
      }
      if (!isSql) {
        continue;
      }
      if (!/^\d+/.test(entry.name)) {
        return yield* Effect.fail(
          `\`migrations\`: migration ${JSON.stringify(entry.name)} has no numeric prefix; name it NNNN_description.sql, since celld applies migrations in the order of their prefixes`,
        );
      }
      if (!isFileName(entry.name)) {
        return yield* Effect.fail(
          `\`migrations\`: migration ${JSON.stringify(entry.name)} must be named with letters, digits, \`.\`, \`_\` and \`-\``,
        );
      }
      files.push({
        file: entry.name,
        content: yield* read(path.join(input.dir, entry.name), () =>
          readFile(path.join(dir, entry.name), "utf8"),
        ),
      });
    }
    return { table: input.table as string | undefined, files };
  });

/**
 * What tells two databases' migrations apart: their table, as celld tracks
 * it, and their files.
 *
 * @param migrations - A database's migrations.
 * @returns A key equal for the same migrations.
 */
export const migrationsKey = (migrations: D1Migrations) =>
  JSON.stringify([migrations.table ?? "d1_migrations", migrations.files]);

/**
 * The D1 Database resource of the stack a declared `d1` binding reaches,
 * through the output its `databaseId` reads, or `undefined` for one that
 * reaches none, such as `Database.lookup`'s.
 *
 * @param item - A `d1` binding as the stack declares it.
 * @returns The Database resource.
 */
export const databaseOf = (item: Item) =>
  Output.isExpr(item.databaseId)
    ? Object.values(Output.upstreamAny(item.databaseId)).find(
        (resource) => resource.Type === Cloudflare.D1.Database.Type,
      )
    : undefined;

/**
 * Each D1 binding of the Worker `fqn` with the Database resource it
 * reaches, in binding order.
 *
 * @param stack - The stack's declared resources.
 * @param fqn - The Worker's FQN.
 * @returns The bindings and their resources.
 */
export const databasesOf = (stack: Declared, fqn: string) =>
  declaredItemsOf(stack, fqn).flatMap((item) => {
    const resource = item.type === "d1" ? databaseOf(item) : undefined;
    return resource === undefined ? [] : [{ binding: item.name, resource }];
  });

/**
 * The migrations of the databases the Worker `fqn` binds, by the database
 * name its resolved binding data `rows` give each, for the databases with
 * files. `migrationsOf` gives a database resource's `migrations` prop.
 *
 * @param stack - The stack's declared resources.
 * @param fqn - The Worker's FQN.
 * @param rows - The Worker's resolved binding data.
 * @param migrationsOf - A Database resource's resolved `migrations` prop.
 * @returns An Effect producing the migrations, or failing with the refusal.
 */
export const workerMigrations = <R>(
  stack: Declared,
  fqn: string,
  rows: readonly BindingRow[],
  migrationsOf: (resource: Declared["resources"][string]) => Effect.Effect<unknown, never, R>,
) =>
  Effect.gen(function* () {
    const names = new Map(
      itemsOf(rows)
        .filter((item) => item.type === "d1" && typeof item.databaseId === "string")
        .map((item) => [item.name, item.databaseId as string]),
    );
    const databases = new Map<string, D1Migrations>();
    for (const { binding, resource } of databasesOf(stack, fqn)) {
      const name = names.get(binding);
      if (name === undefined || databases.has(name)) {
        continue;
      }
      const migrations = yield* readMigrations(yield* migrationsOf(resource)).pipe(
        Effect.mapError((refusal) => `D1 database ${resource.LogicalId}: ${refusal}`),
      );
      if (migrations.files.length > 0) {
        databases.set(name, migrations);
      }
    }
    return databases;
  });

/**
 * The directory of a database's migrations in the Artifact: its name when
 * that is a path organismd takes, else a digest of it.
 */
const migrationsDir = (name: string) =>
  `d1/${
    /^[A-Za-z0-9._-]+$/.test(name) && name !== "." && name !== ".."
      ? name
      : createHash("sha256").update(name).digest("hex").slice(0, 16)
  }`;

/**
 * The Artifact with the migrations of `databases`, by database name: each
 * `d1_databases` entry of one gets its `migrations_dir` (and its
 * `migrations_table`, when named), and `d1Migrations` its files.
 *
 * @param artifact - A Worker's Artifact, its bindings in its config.
 * @param databases - The migrations of the databases it binds.
 * @returns The Artifact, unchanged without migrations.
 */
export const withMigrations = (
  artifact: Artifact,
  databases: ReadonlyMap<string, D1Migrations>,
): Artifact => {
  const entries = artifact.config.d1_databases as Record<string, unknown>[] | undefined;
  if (databases.size === 0 || entries === undefined) {
    return artifact;
  }
  const files = new Map<string, string>();
  const d1Databases = entries.map((entry) => {
    const name = String(entry.database_name);
    const migrations = databases.get(name);
    if (migrations === undefined) {
      return entry;
    }
    const dir = migrationsDir(name);
    for (const { file, content } of migrations.files) {
      files.set(`${dir}/${file}`, content);
    }
    return {
      ...entry,
      migrations_dir: dir,
      ...(migrations.table === undefined ? {} : { migrations_table: migrations.table }),
    };
  });
  if (files.size === 0) {
    return artifact;
  }
  return {
    ...artifact,
    config: { ...artifact.config, d1_databases: d1Databases },
    d1Migrations: [...files].map(([name, content]) => ({ name, content })),
  };
};
