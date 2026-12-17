---
status: accepted
---

# D1 migrations are applied at Commit by organismd

The celld implementation below is historical. Workerd applies migrations through the per-Instance Operator socket as described in [ADR 0027](0027-commit-rolls-the-app-config.md); `POST /apps/{name}/celld` has been removed.

_Amended 2026-12-14 for workerd (amended by [ADR 0027](0027-commit-rolls-the-app-config.md)):_

- Migrations run after the old Instance has handed off to the new one, through the `__organism-operator` service on the Operator socket, not through any `celld d1` command.
- An old Instance that died without handing off doesn't fail the Commit: its migrations wait until the leases it held lapse ([ADR 0030](0030-restart-unready-instances.md)).
- Each migration file runs as one D1 query array (the file's SQL plus its tracking INSERT) in the unchanged `d1_migrations` table.
- Each run is bounded by `d1.migrationTimeoutSeconds` (default 120), replacing `celld.deployTimeoutSeconds`.
- A failure Rolls the App back to the previous Commit. The first-Commit rule (keep the Version, record `migrationError`) is unchanged.
- An Artifact stages at most 32 D1 databases and 1,000 migration files ([ADR 0027](0027-commit-rolls-the-app-config.md#artifact-limits)). Databases that share a `migrations_dir` share its files in memory, so a Commit's plan doesn't grow with the number of databases.
- "Node", "Fleet", "Deployment" and "App token" below read as Instance, Cluster, App Config and nothing: App tokens are removed ([ADR 0028](0028-secrets-are-bindings-in-the-app-config.md)).

A Worker's D1 database needs its schema before the code that reads it serves, and an App's Workers ship as Artifacts that organismd Commits with `celld deploy` (ADR 0004). `celld deploy` never applies migrations; celld applies them only through `celld d1 migrations apply <database> <project>`, which reads the project's `wrangler.json` and its `migrations_dir`, finds a live Node of the Fleet through the bucket's Node leases, and has the database's cell apply and record each pending file in one transaction, in the database's `migrations_table` (`d1_migrations` by default). So organismd applies them itself, as part of the Commit, for every client of its API, not only the Alchemy provider.

## Decision

- **What an Artifact carries.** `d1Migrations` holds the `.sql` files of the databases its `config.d1_databases` declares, each `{name, content}` named by its path in the project, directly inside its database's `migrations_dir` (`migrations` unless the entry sets one), with the numeric prefix celld orders them by. They are part of the Artifact's content address, and left out when empty, so the id of an Artifact without them is unchanged. An entry may set `migrations_dir` and `migrations_table` (a plain identifier); `migrations_pattern` is refused, as celld refuses it. Staging refuses a file outside every declared directory, without the prefix, or not ending in `.sql`.
- **Reply limit.** organismd reads at most 32 MiB of one D1 Operator reply, for a migration as for `POST /apps/{name}/d1/{database}/query` and the migration list, because the Instance writes the reply and the daemon is shared by every App. A larger reply is refused with an error naming the limit, and the Instance keeps running. A reply within the limit is never parsed into a generic JSON tree, which takes many times the memory of small rows' JSON: organismd checks it in place and passes on the bytes workerd wrote, and a migration reads only each statement's `success` and the applied names. Its statements may already have run: a migration that returns more than that fails the Commit although workerd may have recorded it as applied.
- **Once per database.** A database is the cell celld's identity names: its `database_id`, else its `database_name`. Each Worker of a Commit that carries files for a database gives it those migrations; a Worker that binds it with none gives none. The Commit applies each database's migrations once, however many Workers bind it.
- **Conflicts.** Two Workers of a Commit that give one database different files, contents or `migrations_table` are refused with 400, naming both Workers and the database, before any App token is issued or `celld deploy` runs: a database has one schema history. The Alchemy provider refuses the same at plan time, in its stack-wide sweep, naming both Workers and the database (by its name, which is its `database_id` on an Organism), and also refuses one Worker binding one database through two Database resources with different migrations.
- **Ordering.** The migrations run after the Commit's last `celld deploy` succeeds, its record is written, and every Node serves the new Deployment, since celld reaches a database only through a Node that serves a Deployment binding it. Databases are applied one after another in deploy order; each file applies and records in one transaction, so a repeat Commit with the same files applies nothing and a failed one leaves no half-applied file.
- **Failure with a previous Commit.** organismd rolls the App back to its previous Commit through the rollback a cut-short multi-Worker Commit takes. It first records the rollback in the Registry: the record names the previous Commit again, with its own `migrationError` if its migrations had failed too, and is marked `rollingBack`, so a restore or a new lease holder that finds the rollback unfinished holds the App's starts and rolls back again rather than adopt the failed Commit the Fleet serves. Then its starts are held, `roll_back` deploys the recorded `deployed` again with a fresh App token, and a failed rollback reports `rollbackError` and retries with the cleanup backoff. The Commit fails naming the database and the file. Migrations applied before the failure stay; the next Commit resumes from the failed file.
- **Failure on a first Commit.** With no recorded Commit there is nothing to roll back to. The App keeps the new Version, the Commit fails, and the App's view records `migrationError` (kept in its Registry record, printed by `organismctl status` and `app show`, and reported not `converged`), cleared only by a later Commit whose migrations succeed (a Commit giving no database migrations counts, having none to fail), so there is something to fix forward. A rollback onto that Commit keeps its error.
- **How it runs.** `celld d1 migrations apply` runs like `celld deploy`: unconfined, from the cleared environment, with the App's own storage credentials (ADR 0015), against `<bucket>/<app>`, bounded by `celld.deployTimeoutSeconds`, on a project directory organismd writes under the App's data directory and removes afterwards. It reaches the database through the App's Node, whose Landlock domain (ADR 0011) is unchanged. The operator route `POST /apps/{name}/celld` still refuses `d1`, which reads files from organismd's host.

## Considered Options

- **Apply before the deploy.** celld reaches a database only through a Node serving a Deployment that binds it, so a first Commit's database can't be reached yet.
- **Track migrations in Alchemy's `__alchemy_migrations`.** That would mean a second implementation of what celld already records atomically, and only for Alchemy stacks.
- **Expose `celld d1` through the operator route.** It reads a project directory from disk; the route takes no file arguments.
- **Fail a first Commit and roll back to nothing.** That leaves the App with no Version to fix forward from.

## Consequences

- Between the Nodes adopting the new Deployment and the migrations finishing, the new code serves against the old schema for a moment; a failure then rolls it back.
- A daemon crash between the record and the migrations leaves the new Commit recorded with its migrations unapplied and no `migrationError`; the next Commit applies them.
- A Commit whose Nodes don't all serve its Version within the convergence timeout never attempts its migrations: it fails, stays recorded and served, and sets `migrationError` saying its migrations were not applied, until a Commit's migrations succeed.
- celld records each migration by its file name, so renaming an applied file applies it again under its new name; a stack never renames one. (Alchemy's own provider keeps a renamed file's row; an Organism doesn't.)
- The Alchemy provider's plan can't compare migrations whose directory, table or database name waits on another resource; the Worker's reconcile reads them from the Database's recorded attributes, and organismd's Commit refuses a conflict between Workers then.
- celld retries no migration whose answer it didn't get, so a timed-out file may or may not have applied; its tracking table says which.
