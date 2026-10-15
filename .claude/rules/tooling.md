---
paths:
  - "flake.nix"
  - "flake.lock"
  - ".forgejo/workflows/test.yml"
  - "devenv.nix"
  - "devenv.yaml"
  - "Cargo.toml"
  - "nix/**"
---

# Tooling

Keep the explicit stable Rust version in `devenv.nix`, its `rust-overlay` input in `devenv.yaml`/`devenv.lock`, and shared Rust cache behavior when changing build configuration. Make `rust-overlay` follow the root nixpkgs input so the toolchain does not introduce another package collection.

Keep distribution exports thin: `pkgs.callPackage ./nix/package.nix { }` owns the relocatable Rust build, and both it and devenv reuse `nix/celld.nix`. Derive daemon runtime version defaults from `package.celld.version`. Keep private development inputs and JavaScript out of the production closure. Update the source filter and consumer archive allowlists/cleanliness guards together when adding build inputs or unit-test fixtures.

Run `nix flake check --option sandbox true` on x86_64-linux for package changes. The always-running `nix-package` CI job requires the Linux build sandbox and checks a clean source archive; evaluation alone is not build evidence. See `docs/nix.md` for package consumption and source provenance.

The devenv shell provides the pinned celld (packaged from its release binary in `nix/celld.nix`), Bun and Lefthook, the docker CLI `celld deploy` pulls container images with (the engine itself is the host's), `tailscaled` for an Organism that joins a tailnet (organismd requires 1.98.9 or newer; tests use a fake), and MinIO with its `mc` client. Keep `pkgs.nodejs` alongside Bun: Alchemy's Vite/Astro child loader uses `node:module.registerHooks`, which Bun's fallback runtime lacks; use the locked nixpkgs Node rather than relying on a host installation. Install the JS workspace's pinned Oxlint and Oxfmt binaries with `bun install --cwd packages --frozen-lockfile`; run `lefthook install` explicitly to enable repository hooks.

Every checkout shares compiled dependencies through sccache, which the devenv shell sets as `RUSTC_WRAPPER` in client-side mode. It uses a daemon of its own on `${XDG_CACHE_HOME:-~/.cache}/organismctl/sccache-<hash>.sock`, one per sccache build so checkouts on different builds never stop each other's daemon, and every daemon shares the disk cache in `organismctl/sccache` beside it. Incremental compilation is off and dependencies build without debug info (`[profile.dev.package."*"]` in `Cargo.toml`), which keeps `target/` near 700 MB. Keep `RUSTC_WRAPPER` set; a second checkout's cold build gets most Rust crates from the cache.
