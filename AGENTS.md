# AGENTS.md

Guidance for coding agents working in this repository. `CLAUDE.md` is a symlink to this file.

## Commands

```sh
devenv shell          # enter the pinned Rust/tooling environment
devenv test           # fmt check, clippy, and tests in that environment
cargo build
cargo test
```

The devenv shell provides the pinned celld (packaged from its release binary in `nix/celld.nix`), Bun for the Alchemy package, and MinIO with its `mc` client.

## Integration tests

Integration tests live in `tests/` and share the harness in `tests/harness/`. They need the devenv MinIO service, so run them one of two ways:

- `devenv test` starts MinIO, runs the fmt check, clippy and every test, then stops MinIO.
- For a faster loop, run `devenv up` in one terminal and `cargo test` inside `devenv shell` in another.

`Harness::start()` connects to MinIO through `MINIO_PORT` and the `MINIO_ROOT_*` variables (devenv allocates the port, so never assume 9000). `Harness::bucket()` creates a bucket unique to the test and deletes it with its contents when dropped. Tests exercise organismd only through its HTTP API or bucket-visible outcomes, never internal modules.

MinIO is not a celld-qualified backend. Record behavior that differs from qualified backends as a known gap instead of working around it. nixpkgs also flags MinIO insecure because upstream stopped maintaining it; `devenv.yaml` permits that one version for local testing only.

Bumping celld means updating the version and hashes in `nix/celld.nix`, `CELLD_VERSION` in `tests/harness/mod.rs`, and the reference submodule together.

## Architecture

`organismctl` is an orchestrator for [celld](https://github.com/denoland/celld) (self-hosted, distributed Durable Objects) that makes it easy to run more than one application at once.

Use the vocabulary in `CONTEXT.md` (App, Node, Prefix, Artifact, Commit, …) in code, docs, and discussion. Architectural decisions and their rationale live in `docs/adr/`; read them before changing how Apps are isolated, deployed, or configured.

## Dependencies

### Dependency References

| Dependency | Version | Path                         |
| ---------- | ------- | ---------------------------- |
| celld      | 0.6.0   | `.claude/references/celld/` |
