// D1 migrations shipped with a stack (ADR 0020): a D1 database's
// `migrations` directory is read here and its files carried in the Artifact
// of every Worker binding it, under a `migrations_dir` of the database's
// own, and organismd applies them at Commit once the
// App's Commit serves. organismd tracks them in its own table (`d1_migrations`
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
import { type Declared, declaredItemsOf, propsOf } from "./graph.ts";
// Only called, never read as the modules load, so the import cycle is safe.
import { resolveKnown } from "./checks.ts";

/**
 * One migration file: its name in the database's directory and its SQL.
 */
export type MigrationFile = { file: string; content: string };

/**
 * The migrations a D1 database gives the Workers binding it: the table organismd
 * tracks them in, when one is named, and its files, in name order.
 */
export type D1Migrations = { table: string | undefined; files: MigrationFile[] };

/**
 * The table organismd tracks a database's migrations in when it names none.
 */
export const DEFAULT_TABLE = "d1_migrations";

/**
 * A database's `migrations` prop, parsed: none, one waiting on another
 * resource's output (a part of it {@link UNRESOLVED}), one an Organism
 * refuses, or a directory and the table organismd tracks it in, when named.
 */
export type MigrationsInput =
  | { kind: "none" }
  | { kind: "waiting" }
  | { kind: "refused"; refusal: string }
  | { kind: "dir"; dir: string; table: string | undefined };

const isIdentifier = (name: string) => /^[A-Za-z_][A-Za-z0-9_]*$/.test(name);

/**
 * Parses a database's `migrations` prop: a directory, a `{ dir, table }`
 * object, or a Drizzle schema's `{ out }`, as Alchemy's own D1 provider
 * takes it. organismd takes a plain identifier as its tracking table.
 *
 * @param value - The `migrations` prop, resolved as far as it can be.
 * @returns The parsed input.
 */
export const migrationsInput = (value: unknown): MigrationsInput => {
  if (value === UNRESOLVED) {
    return { kind: "waiting" };
  }
  if (typeof value === "string") {
    return { kind: "dir", dir: value, table: undefined };
  }
  if (typeof value !== "object" || value === null) {
    return { kind: "none" };
  }
  const { dir, out, table } = value as { dir?: unknown; out?: unknown; table?: unknown };
  if (dir === UNRESOLVED || out === UNRESOLVED || table === UNRESOLVED) {
    return { kind: "waiting" };
  }
  if (table !== undefined && (typeof table !== "string" || !isIdentifier(table))) {
    return {
      kind: "refused",
      refusal: `\`migrations.table\` ${JSON.stringify(table)} is not a plain identifier, which Organism requires for its tracking table`,
    };
  }
  return typeof dir === "string"
    ? { kind: "dir", dir, table }
    : typeof out === "string"
      ? { kind: "dir", dir: out, table: undefined }
      : { kind: "none" };
};

/**
 * Why an Organism refuses a parsed `migrations` prop, or `undefined`.
 *
 * @param input - The parsed `migrations` prop.
 * @returns The refusal.
 */
export const migrationsRefusal = (input: MigrationsInput) =>
  input.kind === "refused" ? input.refusal : undefined;

/**
 * A name organismd takes as one path component: letters, digits, `.`, `_`
 * and `-`, other than `.` and `..`.
 */
const isPathComponent = (name: string) =>
  /^[A-Za-z0-9._-]+$/.test(name) && name !== "." && name !== "..";

/**
 * The largest numeric prefix organismd takes: an unsigned 64-bit
 * number.
 */
const MAX_PREFIX = 18446744073709551615n;

/**
 * Why organismd can't apply a migration file named `name`, or `undefined` when
 * it can: it needs the numeric prefix it orders migrations by, which fits an
 * unsigned 64-bit number, and organismd a name of letters, digits, `.`, `_`
 * and `-`.
 */
const fileRefusal = (name: string) => {
  const digits = /^\d+/.exec(name)?.[0];
  if (digits === undefined) {
    return `migration ${JSON.stringify(name)} has no numeric prefix; name it NNNN_description.sql, since Organism applies migrations in the order of their prefixes`;
  }
  if (BigInt(digits) > MAX_PREFIX) {
    return `migration ${JSON.stringify(name)} has a numeric prefix that does not fit in an unsigned 64-bit number; use a shorter prefix`;
  }
  return isPathComponent(name)
    ? undefined
    : `migration ${JSON.stringify(name)} must be named with letters, digits, \`.\`, \`_\` and \`-\``;
};

/**
 * Code-point order, as organismd sorts, so a digest never depends on the
 * host's locale.
 */
const byCodePoint = (a: string, b: string) => (a < b ? -1 : a > b ? 1 : 0);

/**
 * Reads the migrations in a parsed `migrations` directory: the `.sql`
 * files directly inside it (relative to the working directory, as Alchemy
 * reads it), each named `NNNN_description.sql` with the numeric prefix
 * organismd applies them in, in code-point order. A subdirectory holding `.sql`
 * files, such as drizzle-kit's layout, is refused, as organismd refuses it.
 *
 * @param input - The parsed `migrations` prop.
 * @returns An Effect producing the migrations (none unless `input` names a
 *   directory), or failing with the refusal.
 */
export const readMigrations = (input: MigrationsInput): Effect.Effect<D1Migrations, string> =>
  Effect.gen(function* () {
    if (input.kind === "refused") {
      return yield* Effect.fail(input.refusal);
    }
    if (input.kind !== "dir") {
      return { table: undefined, files: [] };
    }
    const dir = path.resolve(input.dir);
    const attempt = <A>(what: string, run: () => Promise<A>) =>
      Effect.tryPromise({
        try: run,
        catch: (error) => `\`migrations\`: can't read ${what}: ${String(error)}`,
      });
    const entries = yield* attempt(input.dir, () => readdir(dir, { withFileTypes: true }));
    const files: MigrationFile[] = [];
    for (const entry of entries.sort((a, b) => byCodePoint(a.name, b.name))) {
      if (entry.isDirectory()) {
        const nested = yield* attempt(path.join(input.dir, entry.name), () =>
          readdir(path.join(dir, entry.name), { recursive: true }),
        );
        if (nested.some((name) => String(name).toLowerCase().endsWith(".sql"))) {
          return yield* Effect.fail(
            `\`migrations\`: ${path.join(input.dir, entry.name)} holds .sql files, and Organism reads migrations only from the directory itself, as NNNN_description.sql files`,
          );
        }
        continue;
      }
      if (!entry.name.toLowerCase().endsWith(".sql")) {
        continue;
      }
      const refusal = fileRefusal(entry.name);
      if (refusal !== undefined) {
        return yield* Effect.fail(`\`migrations\`: ${refusal}`);
      }
      files.push({
        file: entry.name,
        content: yield* attempt(path.join(input.dir, entry.name), () =>
          readFile(path.join(dir, entry.name), "utf8"),
        ),
      });
    }
    return { table: input.table, files };
  });

/**
 * What tells two databases' migrations apart: their table, as organismd tracks
 * it, and their files.
 *
 * @param migrations - A database's migrations.
 * @returns A key equal for the same migrations.
 */
export const migrationsKey = (migrations: D1Migrations) =>
  JSON.stringify([migrations.table ?? DEFAULT_TABLE, migrations.files]);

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
 * files. A database's `migrations` waiting on another resource are read
 * from what Alchemy recorded for it (`recordedOf`), which it reconciled
 * before the Worker; with no record there is nothing to ship yet. One
 * database bound through two Database resources with different migrations
 * is refused.
 *
 * @param stack - The stack's declared resources.
 * @param fqn - The Worker's FQN.
 * @param rows - The Worker's resolved binding data.
 * @param recordedOf - A Database resource's recorded attributes.
 * @returns An Effect producing the migrations, or failing with the refusal.
 */
export const workerMigrations = <R>(
  stack: Declared,
  fqn: string,
  rows: readonly BindingRow[],
  recordedOf: (
    resource: Declared["resources"][string],
  ) => Effect.Effect<Record<string, unknown> | undefined, never, R>,
) =>
  Effect.gen(function* () {
    const databaseByBinding = new Map(
      itemsOf(rows)
        .filter((item) => item.type === "d1" && typeof item.databaseId === "string")
        .map((item) => [item.name, item.databaseId as string]),
    );
    const databases = new Map<string, D1Migrations>();
    for (const { binding, resource } of databasesOf(stack, fqn)) {
      const name = databaseByBinding.get(binding);
      if (name === undefined) {
        continue;
      }
      let input = migrationsInput(yield* resolveKnown(propsOf(resource).migrations));
      if (input.kind === "waiting") {
        const recorded = yield* recordedOf(resource);
        input =
          typeof recorded?.migrationsDir === "string"
            ? migrationsInput({ dir: recorded.migrationsDir, table: recorded.migrationsTable })
            : { kind: "none" };
      }
      const migrations = yield* readMigrations(input).pipe(
        Effect.mapError((refusal) => `D1 database ${resource.LogicalId}: ${refusal}`),
      );
      if (migrations.files.length === 0) {
        continue;
      }
      const other = databases.get(name);
      if (other !== undefined && migrationsKey(other) !== migrationsKey(migrations)) {
        return yield* Effect.fail(twoResourcesRefusal(fqn, name));
      }
      databases.set(name, migrations);
    }
    return databases;
  });

/**
 * The refusal for the Worker `fqn` binding the D1 database `label` through
 * two Database resources with different migrations.
 */
export const twoResourcesRefusal = (fqn: string, label: string) =>
  `Worker ${fqn} binds D1 database ${label} through two Database resources with different migrations, and a database has one schema history; bind one Database resource`;

/**
 * The directory of a database's migrations in the Artifact: its name when
 * that is a path organismd takes, else a digest of it.
 */
const migrationsDir = (name: string) =>
  `d1/${isPathComponent(name) ? name : createHash("sha256").update(name).digest("hex").slice(0, 16)}`;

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
