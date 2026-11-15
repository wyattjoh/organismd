---
paths:
  - "devenv.nix"
  - "devenv.yaml"
  - "Cargo.toml"
  - "nix/**"
---

# Tooling

Keep the explicit stable Rust version in `devenv.nix`, its `rust-overlay` input in `devenv.yaml`/`devenv.lock`, and shared Rust cache behavior when changing build configuration. Make `rust-overlay` follow the root nixpkgs input so the toolchain does not introduce another package collection.

The devenv shell provides the pinned celld (packaged from its release binary in `nix/celld.nix`), Bun and Lefthook, the docker CLI `celld deploy` pulls container images with (the engine itself is the host's), `tailscaled` for an Organism that joins a tailnet (organismd requires 1.98.9 or newer; tests use a fake), and MinIO with its `mc` client. Keep `pkgs.nodejs` alongside Bun: Alchemy's Vite/Astro child loader uses `node:module.registerHooks`, which Bun's fallback runtime lacks; use the locked nixpkgs Node rather than relying on a host installation. Install the JS workspace's pinned Oxlint and Oxfmt binaries with `bun install --cwd packages --frozen-lockfile`; run `lefthook install` explicitly to enable repository hooks.

Every checkout shares compiled dependencies through sccache, which the devenv shell sets as `RUSTC_WRAPPER` in client-side mode. It uses a daemon of its own on `${XDG_CACHE_HOME:-~/.cache}/organismctl/sccache-<hash>.sock`, one per sccache build so checkouts on different builds never stop each other's daemon, and every daemon shares the disk cache in `organismctl/sccache` beside it. Incremental compilation is off and dependencies build without debug info (`[profile.dev.package."*"]` in `Cargo.toml`), which keeps `target/` near 700 MB. Keep `RUSTC_WRAPPER` set; a second checkout's cold build gets most Rust crates from the cache.
