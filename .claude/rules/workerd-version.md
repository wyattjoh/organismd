---
paths:
  - "src/workerd-version"
  - "src/workerd.rs"
  - "nix/workerd.nix"
  - "nix/workerd-next.nix"
  - "nix/tests/package-eval.nix"
  - "nix/tests/versions.nix"
  - ".claude/references/workerd"
  - ".claude/references/workerd/**"
---

# Workerd Version

Bump workerd in one change, so `organismd` never refuses to start against its own package. `workerd::check_version` refuses a `workerd` on `PATH` whose `workerd --version` release date differs from `src/workerd-version`, and the integration suite runs against whatever the devenv package provides. The pinned dependency is:

| Dependency | Version      | Path                          |
| ---------- | ------------ | ----------------------------- |
| workerd    | 1.20261201.1 | `.claude/references/workerd/` |

**Pin no release from 1.20261202.1 on yet.** organismd can convert the stored data to the newer layout and `organismctl layout back` takes it back (ADR 0033), but the owner must say yes first. From that release workerd records who leads a Durable Object in `leader.json` and never reads the `own.json` records of earlier ones (`site/docs-site/content/docs/cluster.md` upstream), so it starts normally on an existing bucket and serves every Durable Object, D1 database, KV namespace, Queue and Workflow empty, with no error. **Never run a later release on a real bucket outside organismd, not even once:** its first few writes go over the earlier release's log files and destroy the stored data for good, so going back finds nothing (3 of 3 runs with 1.20261229.1, ORG-249). Try one only on a scratch bucket. From 1.20261229.1 it also ignores the pending alarms under `v1/alarms/`. Seen with both releases on one bucket (Coordinate finding f57).

`layout_of` (`src/workerd.rs`) names the layout of stored data each release needs (ADR 0032), and organismd refuses to start on a pinned release it doesn't name. A release that lays data out differently gets a new number, and organismd then refuses every App recorded in an earlier one until a conversion exists.

## Bump checklist

- Before anything else, start the new release on a scratch bucket the pinned one wrote (Durable Object, D1, KV and a pending alarm), read it all back, write more, and start the pinned release on it again. Stop if either direction loses anything: a running Organism needs a way back.
- Run the suites on a Landlock host with `ORGANISM_REQUIRE_SANDBOX=1`: a release may read a host path at start that `HOST_READ` in `src/sandbox.rs` doesn't grant, and nothing without the sandbox shows it.
- `src/workerd.rs` `layout_of`: add the release, after comparing its storage format with the pinned one's. The same number as before only if stored data is read and written the same way both ways.
- `src/workerd-version`: the single source. `src/workerd.rs` embeds it (read it through `version()`) and `nix/workerd.nix` reads it, so the daemon and the package cannot disagree. Keep the `1.<yyyymmdd>.<n>` shape: the release date is derived from it.
- `nix/workerd.nix`: replace each platform's `sha512` with the npm registry's integrity value of the matching package (`dist.integrity` of `https://registry.npmjs.org/@cloudflare/workerd-linux-64/<version>` and `workerd-darwin-arm64`), without its `sha512-` prefix.
- `nix/workerd-next.nix`: the release after the pinned one, which tests run organismd on (`integration-tests.md`) and no package holds. Move it on, or point the tests that use it elsewhere, once the pin reaches it.
- `src/workerd/workerd.capnp`: replace it with the release's `src/workerd/server/workerd.capnp`, unchanged.
- Leave `packages/bun.lock` and `website/bun.lock` alone. `workerd` resolves there through `@alchemy.run/cloudflare-runtime`, which pins one exact version for `alchemy dev`; it may differ from `src/workerd-version`, and no override forces it.
- `nix/tests/package-eval.nix` (`package.workerd.version`) and `nix/tests/versions.nix` (`workerd <yyyy-mm-dd>`): update both assertions.
- `src/workerd.rs` tests name the release (`1.20261201.1`, `requires release 2026-12-01`); update them.
- The `AGENTS.md` Dependency References table, and the reference submodule: pin `.claude/references/workerd` to the release tag's exact commit in detached HEAD. Reserve `.gitmodules`' `branch` setting for actual branches, since a tag there breaks `git submodule update --remote`.
- `tools/organism-migrate` fixtures and docs that name the release (`snapshot.capnp`, `tests/export.rs`, `src/workflow.cjs`, `README.md`), and the pinned-release limitations in `packages/alchemy/README.md`. Find them with `rg -F '<old version>'` outside `.claude/references/`.

Then recheck the behaviour organismd relies on in the new release's source under `.claude/references/workerd/`, fix organismd where it moved, and update this list: the Config schema (`src/workerd/workerd.capnp` and the `src/workerd/config.rs` generator), cluster-mode frames and Operator socket routes (ADR 0023), the Workflow and Durable Object wire format (`tools/organism-migrate`), the router's request body cut-off (`src/workerd/config/router.js`), the log format that `src/layout/log.rs` replays (with its fixtures under `src/layout/tests/alarm-index`, written by the newer release), the statements that make the alarm index's schema (`alarms::SCHEMA`, compared to the letter: `layout back` refuses an index with any other), that an object gets its `leader.json` before it can set an alarm (`Leaders::open_fresh`, on which `src/layout/back.rs` relies to leave rows out), that the older workerd adopts the alarm entries of a node without a `nodes/<node>.json` (`alarms::NODE` in `src/layout/alarms.rs`), and the Assets and HTML routing behaviour (INFRA-482 documents a Range request that the pinned release answers with 200).

The router's cut-off relies on four things: a stream that errors reaches the called Worker as an ordinary end of body, aborting the whole request makes that Worker's read throw, the abort may arrive 20 ms late (`ABORT_DELAY_MS`) as long as the body stays open until then, and a `GET` or `HEAD` body is forwarded only as it arrived. The `public_router_*` tests in `tests/workerd_activation.rs` show when one of them changes.
