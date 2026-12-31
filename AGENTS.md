# AGENTS.md

Guidance for coding agents working in this repository. `CLAUDE.md` is a symlink to this file.

## Commands

```sh
devenv shell          # enter the pinned Rust/tooling environment
devenv test           # fmt check, clippy, package checks, and every test
cargo build
cargo test
nix flake check --option sandbox true  # distribution packages/checks; x86_64-linux builder
organismctl token create --name <repo>-ci --stack <Stack> --stage prod  # a deploy API token (ADR 0016)

```

`organismctl` orchestrates [workerd](https://github.com/cloudflare/workerd) to run more than one application at once. Use the vocabulary in `CONTEXT.md` (App, Instance, Cluster, Prefix, Artifact, Commit, …) in code, docs, and discussion. Read the relevant decisions in `docs/adr/` before changing how Apps are isolated, deployed, or configured.

Keep `README.md` to installation, the shortest getting-started guide and pointers; everything else belongs in `docs/`. Write `docs/` and `website/docs/` for people, briefly; put exact behavior, edge cases and internals in `skills/*/references/` or a website page's `<!-- agents -->` blocks (`docs/contributing.md`, "Agent skills").

Detailed, file-scoped guidance lives in `.claude/rules/`: `tooling.md`, `integration-tests.md`, `access.md`, `daemon.md`, `alchemy.md`, `console.md`, `assets.md`, `state.md`, `secrets.md`, `tailscale.md`, `sandbox.md`, `public.md`, `storage.md`, and `workerd-version.md`. Load the rules matching the paths you touch.

Never let a Redacted value reach the bucket in plaintext: the State service seals it (ADR 0017, `state.md`).

Never cite a cap on the number of Tailscale Services as a constraint or motivation; it doesn't bind this project. Weigh Tailscale Service designs on routing, Funnel, TLS, and isolation instead.

## Dependency References

| Dependency | Version | Path |
| ---------- | ------- | ---- |
| workerd | 1.20261229.1 | `.claude/references/workerd` |
