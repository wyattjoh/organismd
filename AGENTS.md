# AGENTS.md

Guidance for coding agents working in this repository. `CLAUDE.md` is a symlink to this file.

## Commands

```sh
devenv shell          # enter the pinned Rust/tooling environment
devenv test           # fmt check, clippy, and tests in that environment
cargo build
cargo test
```

## Architecture

`organismctl` is an orchestrator for [celld](https://github.com/denoland/celld) (self-hosted, distributed Durable Objects) that makes it easy to run more than one application at once.

Use the vocabulary in `CONTEXT.md` (App, Node, Prefix, Artifact, Commit, …) in code, docs, and discussion. Architectural decisions and their rationale live in `docs/adr/`; read them before changing how Apps are isolated, deployed, or configured.

## Dependencies

### Dependency References

| Dependency | Version | Path                         |
| ---------- | ------- | ---------------------------- |
| celld      | 0.6.0   | `.claude/references/celld/` |
