---
status: accepted
---

# D1 migrations are applied at Commit by organismd

A Worker's D1 database needs its schema before the code that reads it serves. organismd applies migrations as part of the Commit for every client of its API, not only the Alchemy provider. Workerd replaces the original `celld d1 migrations apply` mechanism without changing the migration table or filenames.

## Decision

- **What an Artifact carries.** `d1Migrations` holds the `.sql` files of the databases its `config.d1_databases` declares, each `{name, content}` named by its path in the project, directly inside its database's `migrations_dir` (`migrations` unless the entry sets one), with the numeric prefix that orders them. They are part of the Artifact's content address, and left out when empty, so the id of an Artifact without them is unchanged. An entry may set `migrations_dir` and `migrations_table` (a plain identifier); `migrations_pattern` is refused. Staging refuses a file outside every declared directory, without the prefix, or not ending in `.sql`.
- **Once per database.** A database is identified by its deployed `database_id`, else its `database_name`. A Worker that binds the database with no files gives it none. Workers that supply different files, contents or `migrations_table` for the same database are refused with 400 before any Instance is replaced. The Alchemy provider also refuses these conflicts when it can resolve the declarations at plan time.
- **Ordering.** After the candidate is ready, its predecessor hands off and exits before the candidate attempts migrations. The candidate is private and the previous Registry record remains authoritative during migration. Databases are applied one after another in declaration order. For each, create the tracking table if absent and read the applied names. Use one D1 query array per pending file, containing the file SQL and a parameterized tracking `INSERT` in the same transaction. The table is `d1_migrations` by default and its columns remain `id`, `name` and `applied_at` with celld's schema. `d1.migrationTimeoutSeconds` (default 120) bounds this phase as a whole.
- **Failure with a previous Commit.** Drain the candidate and restore the previous acknowledged Config through the normal workerd restore path. Retain the previous Commit and any `migrationError` in the Registry. If restore fails, the App restarts from that record with the usual backoff. The Commit fails naming the database and, for a file failure, the file. An earlier successful file remains applied; the next Commit resumes from the failed file.
- **Failure on a first Commit.** There is nothing to roll back to. Acknowledge the new Config with its `migrationError` for fix-forward, but fail the Commit. The error is displayed by `organismctl status` and `app show` and persists across restore. A later Commit clears it on success (including a Commit with no migrations).
- **Operator access.** The candidate and acknowledged Instance expose the private `__organism-operator` Worker only through its inherited Unix socket. It uses the same generated D1 identities as the App's Workers. On the management API, `POST /apps/{name}/d1/{database}/query` accepts a D1 `{sql, params?}` object or an array of them; `GET /apps/{name}/d1/{database}/migrations` lists the tracking rows in application order (or `[]` before the table exists). Both require the Operator capability and App reach, return 404 for an unbound identity, 409 while a Roll owns the App, and 503 without a ready Instance. The SQL request body limit is `operator.maxBodyBytes` (default 100 MiB). On the management Unix socket, use `organismctl d1 <app> execute <database> --command '<sql>'` and `organismctl d1 <app> migrations list <database>`.

## Considered Options

- **Apply before handing off the old Instance.** Old code might read a schema that only the new code understands.
- **Track migrations in Alchemy's `__alchemy_migrations`.** That would create a second history and only serve Alchemy stacks.
- **Fail a first Commit and roll back to nothing.** That leaves no Version to fix forward from.

## Consequences

- A Roll that carries files pauses App traffic after the old Instance hands off, even when it finds no pending files. A failed Roll restores the previous code, not its previous schema: earlier files might already be applied. Write migrations so the previous code can still use that schema if deployment fails.
- A daemon crash before publication restores only the previously acknowledged Config (or leaves a first App idle). Successful D1 files may already have committed. A timeout or lost answer does not prove that SQL didn't run; the tracking table says which files committed. Restore never reapplies files, and the next Commit skips recorded names.
- Renaming an already applied file causes it to be applied again under its new name. Keep names stable.
