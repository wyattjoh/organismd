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
