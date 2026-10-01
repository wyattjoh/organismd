---
paths:
  - "nix/celld.nix"
  - "tests/harness/mod.rs"
  - ".claude/references/celld"
  - ".claude/references/celld/**"
---

# Celld Version

When bumping celld, update the version and hashes in `nix/celld.nix`, `CELLD_VERSION` in `tests/harness/mod.rs`, and the reference submodule together. The pinned dependency is:

| Dependency | Version | Path                        |
| ---------- | ------- | --------------------------- |
| celld      | 0.6.0   | `.claude/references/celld/` |
