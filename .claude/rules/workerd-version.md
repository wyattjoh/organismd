---
paths:
  - "src/workerd-version"
  - "src/workerd.rs"
  - "nix/workerd.nix"
  - "nix/tests/package-eval.nix"
  - "nix/tests/versions.nix"
  - ".claude/references/workerd"
  - ".claude/references/workerd/**"
---

# Workerd Version

Bump workerd in one change, so `organismd` never refuses to start against its own package. `workerd::check_version` refuses a `workerd` on `PATH` whose `workerd --version` release date differs from `src/workerd-version`, and the integration suite runs against whatever the devenv package provides. The pinned dependency is:

| Dependency | Version      | Path                          |
| ---------- | ------------ | ----------------------------- |
| workerd    | 1.20261117.1 | `.claude/references/workerd/` |

## Bump checklist

- `src/workerd-version`: the single source. `src/workerd.rs` embeds it (`VERSION`) and `nix/workerd.nix` reads it, so the daemon and the package cannot disagree. Keep the `1.<yyyymmdd>.<n>` shape: the release date is derived from it.
- `nix/workerd.nix`: replace each platform's `sha512` with the npm integrity value of the matching `@cloudflare/workerd-*` optional dependency in `packages/bun.lock` (`workerd-linux-64`, `workerd-darwin-arm64`).
- `packages/bun.lock`: `workerd` resolves there through Alchemy, with no `package.json` entry of its own; confirm it still matches, since the `nix/workerd.nix` hashes come from it.
- `nix/tests/package-eval.nix` (`package.workerd.version`) and `nix/tests/versions.nix` (`workerd <yyyy-mm-dd>`): update both assertions.
- `src/workerd.rs` tests name the release (`1.20261117.1`, `requires release 2026-11-17`); update them.
- The `AGENTS.md` Dependency References table, and the reference submodule: pin `.claude/references/workerd` to the release tag's exact commit in detached HEAD. Reserve `.gitmodules`' `branch` setting for actual branches, since a tag there breaks `git submodule update --remote`.
- `tools/organism-migrate` fixtures and docs that name the release (`snapshot.capnp`, `tests/export.rs`, `src/workflow.cjs`, `README.md`), and the pinned-release limitations in `packages/alchemy/README.md`. Find them with `rg -F '<old version>'` outside `.claude/references/`.

Then recheck the behaviour organismd relies on in the new release's source under `.claude/references/workerd/`, fix organismd where it moved, and update this list: the Config schema (`src/workerd_capnp.rs` and the `src/app_config.rs` generator), cluster-mode frames and Operator socket routes (ADR 0023), the Workflow and Durable Object wire format (`tools/organism-migrate`), the router's request body cut-off (`src/workerd/config/router.js`), and the Assets and HTML routing behaviour (INFRA-482 documents a Range request that the pinned release answers with 200).

The router's cut-off relies on four things: a stream that errors reaches the called Worker as an ordinary end of body, aborting the whole request makes that Worker's read throw, the abort may arrive 20 ms late (`ABORT_DELAY_MS`) as long as the body stays open until then, and a `GET` or `HEAD` body is forwarded only as it arrived. The `public_router_*` tests in `tests/workerd_activation.rs` show when one of them changes.
