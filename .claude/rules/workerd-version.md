---
paths:
  - "src/workerd-version"
  - "src/workerd.rs"
  - "nix/workerd.nix"
  - "nix/workerd-previous.nix"
  - "nix/workerd-build.sh"
  - "nix/workerd-build-env.nix"
  - "nix/workerd-connect-tls.patch"
  - "nix/tests/package-eval.nix"
  - "nix/tests/versions.nix"
  - ".claude/references/workerd"
  - ".claude/references/workerd/**"
---

# Workerd Version

Bump workerd in one change, so `organismd` never refuses to start against its own package. `workerd::check_version` refuses a `workerd` on `PATH` whose `workerd --version` release date differs from `src/workerd-version`, and the integration suite runs against whatever the devenv package provides. The pinned dependency is:

| Dependency | Version      | Path                          |
| ---------- | ------------ | ----------------------------- |
| workerd    | 1.20261229.1 | `.claude/references/workerd/` |

**Never run a release from 1.20261202.1 on by hand on data that an earlier one wrote, not even once.** It never reads the `own.json` records of earlier releases, so it starts normally and serves every Durable Object, D1 database, KV namespace, Queue and Workflow empty, with no error, and its first few writes go over the earlier log files and destroy the stored data for good (3 of 3 runs with 1.20261229.1, ORG-249). Only organismd may start it on such data, after converting it (ADR 0033); `organismctl layout back` takes it back. Nor run an earlier release on converted data. Try either only on a scratch bucket.

`layout_of` (`src/workerd.rs`) names the layout of stored data each release needs (ADR 0032), and organismd refuses to start on a pinned release it doesn't name. A release that lays data out differently gets a new number, and organismd then refuses every App recorded in an earlier one until a conversion exists.

## Our Linux build

On x86_64-linux `nix/workerd.nix` installs our own build of the pinned release with `nix/workerd-connect-tls.patch`, which adds `ExternalServer.connectTlsOptions`: TLS for `connect()` inside the Outbound filter's tunnel (ADR 0035). macOS and `nix/workerd-previous.nix` take Cloudflare's binary from npm. Both builds print the same `--version`, so organismd can't tell them apart; `connect_uses_tls_through_the_apps_filter` (`tests/outbound.rs`) fails on one without the patch.

For each release, or a change to the patch:

1. Rebase the patch on the release's tag in a clone of workerd. `src/rust/cxx/kj-hyper/client.rs` is the part likely to move. If upstream has added a field to `ExternalServer`, renumber ours and move it in `src/workerd/filter.capnp` too. If upstream can do this by itself, drop the patch, the script and `patched`.
2. Set `commit` in `nix/workerd-build.sh` to the tag's commit and run `nix/workerd-build.sh <work directory>` on x86_64 Linux. It builds with Cloudflare's release config, runs the upstream tests that cover the patch, and prints the file and its hash. With 8 jobs it takes about 20 minutes, 3 hours of CPU time and 25 GB of disk. Don't expect a second build to be identical.
3. In `nix/workerd.nix`, set `patched.x86_64-linux.hash`, and `build` to 1 for a new release or one more for another build of the same. Never replace a published asset.
4. Publish only when the user asks: a GitHub release of `wyattjoh/organismd` tagged `workerd-v<version>-organism.<build>`, marked as a pre-release, with notes that name no host, with the file as `workerd-linux-64`, and the patch and workerd's `LICENSE` beside it. Until then only a machine that has the file in its store can build: `nix-store --add-fixed sha256 workerd-linux-64`. CI can't.

## Bump checklist

- Before anything else, start the new release on a scratch bucket the pinned one wrote (Durable Object, D1, KV and a pending alarm), read it all back, write more, and start the pinned release on it again. Stop if either direction loses anything: a running Organism needs a way back.
- Run the suites on a Landlock host with `ORGANISM_REQUIRE_SANDBOX=1`: a release may read a host path at start that `HOST_READ` in `src/sandbox.rs` doesn't grant, and nothing without the sandbox shows it.
- `src/workerd.rs` `layout_of`: add the release, after comparing its storage format with the pinned one's. The same number as before only if stored data is read and written the same way both ways.
- `src/workerd-version`: the single source. `src/workerd.rs` embeds it (read it through `version()`) and `nix/workerd.nix` reads it, so the daemon and the package cannot disagree. Keep the `1.<yyyymmdd>.<n>` shape: the release date is derived from it.
- `nix/workerd.nix`: replace `sha512` with the npm registry's integrity value (`dist.integrity` of `https://registry.npmjs.org/@cloudflare/workerd-darwin-arm64/<version>`), without its `sha512-` prefix, and `patched` as above.
- `nix/workerd-previous.nix`: the last release that reads layout 1, which tests run organismd on (`integration-tests.md`) and no package holds. Leave it while organismd converts from layout 1; a release with another layout needs one more.
- `src/workerd/workerd.capnp`: replace it with the release's `src/workerd/server/workerd.capnp` unchanged: without our patch's option, which is in `src/workerd/filter.capnp` instead. Check that file's layout against the release's `ExternalServer`.
- Leave `packages/bun.lock` and `website/bun.lock` alone. `workerd` resolves there through `@alchemy.run/cloudflare-runtime`, which pins one exact version for `alchemy dev`; it may differ from `src/workerd-version`, and no override forces it.
- `nix/tests/package-eval.nix` (`package.workerd.version` and its `src.url`) and `nix/tests/versions.nix` (`workerd <yyyy-mm-dd>`): update both assertions.
- `src/workerd.rs` tests name the release (`1.20261229.1`, `requires release 2026-12-29`); update them.
- The `AGENTS.md` Dependency References table, and the reference submodule: pin `.claude/references/workerd` to the release tag's exact commit in detached HEAD. Reserve `.gitmodules`' `branch` setting for actual branches, since a tag there breaks `git submodule update --remote`.
- Leave `tools/organism-migrate` on 1.20261201.1 (`snapshot.capnp`, `tests/export.rs`, `src/workflow.cjs`, `README.md`): it writes layout 1, and its fixtures read that back with the previous release.
- Other docs that name the release. Find them with `rg -F '<old version>'` outside `.claude/references/`, and recheck the pinned-release limitations in `packages/alchemy/README.md`.

Then recheck the behaviour organismd relies on in the new release's source under `.claude/references/workerd/`, fix organismd where it moved, and update this list: the Config schema (`src/workerd/workerd.capnp` and the `src/workerd/config.rs` generator), cluster-mode frames and Operator socket routes (ADR 0023), the Workflow and Durable Object wire format (`tools/organism-migrate`), the router's request body cut-off (`src/workerd/config/router.js`), the V8 flags `heap_flags` sets (workerd refuses to start on one V8 no longer knows, and only a delegated cgroup or the launcher's real-workerd tests set them), what `src/workerd/config/copier/copier.js` takes for granted (workerd's SQLite limits and virtual table modules, FTS5's options and shadow tables, and that an `alarm()` which never returns keeps its alarm) and `write.js` beside it (how SQLite begins and keeps a statement's text, FTS5's settings, that a row may have one value more than can be bound, and that `deleteAlarm()` takes an alarm its handler holds), the log format that `src/layout/log.rs` replays (with its fixtures under `src/layout/tests/alarm-index`, written by the newer release), the statements that make the alarm index's schema (`alarms::SCHEMA`, compared to the letter: `layout back` refuses an index with any other), that an object gets its `leader.json` before it can set an alarm (`Leaders::open_fresh`, on which `src/layout/back.rs` relies to leave rows out), that `--multithreaded=off` still gives one thread (ADR 0034), that the older workerd adopts the alarm entries of a node without a `nodes/<node>.json` (`alarms::NODE` in `src/layout/alarms.rs`), and the Assets and HTML routing behaviour (INFRA-482 documents a Range request that the pinned release answers with 200).

Recheck also how workerd computes a Durable Object's ID (`src/workerd/server/actor-id-impl.c++`), which `src/objects/ids.rs` repeats, and that it takes a name of any length and digests it in WTF-8, unpaired surrogates included. Make the IDs in `src/objects/fixtures/ids.json` again with the new release.

The router's cut-off relies on four things: a stream that errors reaches the called Worker as an ordinary end of body, aborting the whole request makes that Worker's read throw, the abort may arrive 20 ms late (`ABORT_DELAY_MS`) as long as the body stays open until then, and a `GET` or `HEAD` body is forwarded only as it arrived. The `public_router_*` tests in `tests/workerd_activation.rs` show when one of them changes.

**Storage endpoint.** organismd answers an Instance's listings and reads of `v1/nodes/` itself (ADR 0039). On an upgrade, recheck in `src/workerd/server/cluster/` that the S3 client still uses path-style URLs, sorted queries, `UNSIGNED-PAYLOAD` and single-request PUTs for node records, that nothing outside the App's Instances writes there, and that the listing it sends is still `list-type=2&prefix=<app>/v1/nodes/` alone: any other query goes to the store and is billed. `tests/storage_endpoint.rs` fails when it does. Recheck `Timing::DEFAULT` too (`logic/lease.rs`): `LEASE` and `SERVES` in `src/storage/endpoint.rs` are its `lease_ms` and that less `safety_ms`, and a longer one could let an Instance outlive organismd's Bucket lease. And that a node's renewal still changes only `expires_ms` and `write`, names the version it replaces, and tells its own record by `instance` (`registry.rs` `renew`).
