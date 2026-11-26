---
paths:
  - "nix/celld.nix"
  - "tests/harness/mod.rs"
  - ".claude/references/celld"
  - ".claude/references/celld/**"
---

# Celld Version

When bumping celld, update the version and hashes in `nix/celld.nix`, `CELLD_VERSION` in `tests/harness/mod.rs`, and the reference submodule together. Refresh `REMOVED_ENV` and `REMOVED_ENV_PREFIXES` in `src/celld.rs` from the new release's `crates/celld/env_vars.rs` (`REMOVED`, `REMOVED_PREFIX`), each with the first release tag whose source refuses it. Pin the reference to the release tag's exact commit in detached HEAD; reserve `.gitmodules`' `branch` setting for actual branches, since a tag there breaks `git submodule update --remote`. The pinned dependency is:

| Dependency | Version | Path                        |
| ---------- | ------- | --------------------------- |
| celld      | 0.6.3   | `.claude/references/celld/` |

## Bump checklist

organismd relies on celld behaviour its docs don't promise (ADR 0001: stock celld, alpha operator API), and a bump can break any of it without a compile error. Before landing a bump, recheck each item below in the new release's source under `.claude/references/celld/` (search for the quoted name; paths are under `crates/celld/`), fix organismd where it moved, and update this list. `celld::check_version` refuses a celld whose `celld version` differs from the daemon config's `celld.version`, which the test harness fills from `CELLD_VERSION`, so the integration suite runs against the new release only once the pins move. Then `rg -F '<old version>'` outside `.claude/references/` for the docs, examples and test fixtures that name it.

**Flags and env organismd sets or controls.** Most are undocumented; each must still exist, mean the same, and accept organismd's value:

- `--no-control-plane`: `Celld::spawn` passes it to every Node (`main/cli.rs`).
- `CELLD_CLOUD` and `CELLD_TEST_BUCKET`: controlled (`CONTROLLED_ENV`), so neither the daemon's environment nor an App's `env` can turn on the control plane or a fixture bucket (`main/cli.rs`, `env_vars.rs`).
- `CELLD_ASSET_CACHE_DIR`: controlled, and set to `<node dir>/assets` by `Celld::spawn` (`assets.rs`).
- `CELLD_REEXEC_PROBE_SIGNING_KEY` and `CELLD_TEST_DATA_DIR`: in `NODE_ENV`, so no App sets what celld manages across a credential re-exec (`peer_probe.rs` `REEXEC_SIGNER_ENV`) or the data directory, which celld otherwise takes from `CELLD_WATCH` (`main.rs`).
- `CELLD_TTL_MS`: not controlled, but `celld::TTL_ENV` and `celld::DEFAULT_TTL` (10000 ms) must still be celld's Node lease lifetime in milliseconds and its default (`machine.rs` and `actor.rs` `positive_or("CELLD_TTL_MS", 10_000)`, `env_vars.rs`), since a fenced Node (exit 3) restarts only after it (`Backoff::node_delay`, celld's `docs/guarantees.md` supervisor contract).
- `CELLD_DEPLOY_POLL_S`: set to `DEPLOY_POLL_S` (about a century) so only organismd's forced `POST /reload` makes a Node adopt a Deployment; still validated as a positive count by `generation.rs`, and `the_deploy_poll_interval_fits_celld_s_pointer_watcher` must still pass. Check that only the pointer watcher reads the selector after boot (see [Daemon](daemon.md)).

**Parsed output.** Each parser must still match what celld writes:

- `celld deploy --json`: one row on stdout whose `version` `Celld::deploy` reads (celld 0.6.3's `fleet.rs` `Deployed`: `worker`, `version`, `location`, `dry_run`).
- The selector's `script_name`: `read_selector` in `src/supervisor/commit.rs` reads `script_name`, `version` and `prefix` from `<app>/deploy/current.json` (`protocol.rs` `DeployPointer`, where `script_name` is optional); a restore and `release_starts` depend on it.
- `cell_console`: `log::celld_line` takes a Worker's console line only at INFO with `cell_console:` as the first target after the level, and the `ERROR `/`WARN ` prefixes (`js.rs` `target: "cell_console"`). Also recheck that an App's `env` still can't change the log format (see [Daemon](daemon.md)).
- Hydration lines, target `celld::ltx_repl: ` (`src/celld/hydration.rs` against `crates/celld/ltx_repl.rs`): INFO `paged remote replica` (`cell`, `to`), INFO `event="restore_plan"` with `paged=true` (`objects`, `bytes`), INFO `event="paged_hydrated"` (`pages`, `faults`, `steps`, `elapsed_ms`), WARN `paged hydration stopped` and `paged hydration could not open the cell`, INFO `event="eviction_durability_barrier"` (`epoch`); plus the paged file at `<watch>/<cell>/ltx/e<to>/db.sqlite`, `CELLD_LTX_HYDRATE_MBPS`'s default (16) and `main.rs`'s `paged_gate` line, which `tests/status.rs` waits on.
- `celld d1 migrations apply <database> <project> --bucket --region --endpoint`: `Celld::migrate_d1` reads `Applied <file>` lines off stderr (`d1_cli.rs` `note!`) as the files applied, and names a failure's file from the `apply <file>` context of celld's error (`Reachable::apply`). It also relies on `read_d1_project` reading `wrangler.json` with `d1_databases` `database_name`, `database_id`, `migrations_dir` and `migrations_table`, on celld's identity (`database_id`, else `database_name`), and on each file applying and recording in one transaction in that table. `tests/d1_migrations.rs` asserts both lines (ADR 0020).
- `celld diagnose --json`: `src/celld/store_diagnosis.rs` reads one JSON row per check with `check` and `verdict` (`"fail"` counts), the exit status as the summary, the top-level `Error: <category>: …` line, object_store's `status code: NNN` and the S3 `<Code>` (`fleet.rs` `Check`). Its tests' recorded outputs must still read the same way.

**Removed keys.** Diff `REMOVED_ENV` and `REMOVED_ENV_PREFIXES` (`src/celld.rs`) against `env_vars.rs`' `REMOVED` and `REMOVED_PREFIX`: add each newly removed key with the first release tag that refuses it. At 0.6.3 every entry, and the `CELLD_VAR_` prefix, is 0.5.0's. `app.rs`' `refuses_env_keys_celld_removed_naming_the_release` covers the refusal.

**`celld.*` config variables.** The daemon config sets these on every Node whose App's `env` doesn't, in `Supervisor::node_env` (`celld.ltxRetentionSeconds` on its own, the other three through `CelldConfig::node_limits`); each must still exist in `env_vars.rs` with the same unit:

| Config key                  | celld variable                 | Unit                        |
| --------------------------- | ------------------------------ | --------------------------- |
| `celld.ltxRetentionSeconds` | `CELLD_LTX_RETENTION_SECS`     | seconds (`ltx_repl.rs`)     |
| `celld.idleEvictSeconds`    | `CELLD_IDLE_EVICT_S`           | seconds, positive (`actor.rs`) |
| `celld.maxResidentCells`    | `CELLD_MAX_RESIDENT_CELLS`     | count (`main.rs`)           |
| `celld.maxRequestBodyBytes` | `CELLD_MAX_REQUEST_BODY_BYTES` | bytes (`main.rs`)           |

`Config::validate` bounds `celld.maxRequestBodyBytes` by `config::MAX_REQUEST_BODY_BYTES` (1 GiB), which mirrors celld's `DEFAULT_MAX_REQUEST_BODY_BYTES` (`actor.rs`), the default and ceiling `main.rs` enforces; update it when celld's moves, since a Node given more refuses to start.
