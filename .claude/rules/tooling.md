---
paths:
  - "flake.nix"
  - "flake.lock"
  - ".forgejo/workflows/test.yml"
  - ".github/workflows/**"
  - "devenv.nix"
  - "devenv.yaml"
  - "Cargo.toml"
  - "nix/**"
---

# Tooling

Keep the explicit stable Rust version in `devenv.nix`, its `rust-overlay` input in `devenv.yaml`/`devenv.lock`, and shared Rust cache behavior when changing build configuration. Make `rust-overlay` follow the root nixpkgs input so the toolchain does not introduce another package collection.

Keep distribution exports thin: `pkgs.callPackage ./nix/package.nix { }` owns the relocatable Rust build, and both it and devenv reuse `nix/workerd.nix`. Derive daemon runtime version defaults from the selected runtime package's `version`. Keep private development inputs and JavaScript out of the production closure. Update the source filter and consumer archive allowlists/cleanliness guards together when adding build inputs or unit-test fixtures.

CI installs devenv from the nixpkgs in `flake.lock` (`.forgejo/actions/devenv/action.yml`), never from the unpinned registry `nixpkgs`. When updating `flake.lock`, check that its devenv for x86_64-linux is in cache.nixos.org.

`.github/workflows/` mirrors `.forgejo/workflows/` for GitHub-hosted runners and reuses `.forgejo/actions/devenv` and `.forgejo/scripts/`; change both forges' workflows together. Forgejo reads only the first of `.forgejo/workflows`, `.gitea/workflows` and `.github/workflows` that exists. Renovate runs only on Forgejo, and releases only on GitHub. Pin every external action to a full commit hash with its exact version in a comment (`uses: actions/checkout@<sha> # v7.0.1`), never to a tag, and use the same hash on both forges. `.github/scripts/` holds the npm publication script; `docs/ci.md` documents the GitHub workflows and their switches.

`nix/tests/sandbox-vm.sh` runs Rust test binaries under the sandbox in a virtual machine (`nix/tests/sandbox-vm.nix`, `linuxPackages_latest` of the nixpkgs in `flake.lock`), for hosts whose kernel lacks Landlock ABI 9. GitHub's `sandbox-vm` job runs it, on trial: `ci-complete` does not need it yet. When updating `flake.lock`, run it. Never let it skip or fall back to emulation. See `nix/tests/README.md`.

Run `nix flake check --option sandbox true` on native x86_64-linux capacity for strict package acceptance. The approved execution split keeps the `nix-package` CI job (skipped only on a pull request that changes none of its inputs) inside existing rootless Podman isolation with Nix explicitly `sandbox = false`; its clean-archive checks are not native sandbox evidence. Require separate strict native NixOS checks of the exact committed source for this implementation, and record both boundaries honestly. Keep runner privileges and host daemon sockets unchanged. See `docs/nix.md` for consumption, source provenance and acceptance requirements; evaluation alone is not build evidence.

The devenv shell provides the pinned workerd (`nix/workerd.nix`), Bun and Lefthook, OpenSSL (the CLI https test), `tailscaled` for an Organism that joins a tailnet (organismd requires 1.98.9 or newer; tests use a fake), and SeaweedFS as the disposable S3 service with writable embedded IAM for integration tests. Keep `pkgs.nodejs` alongside Bun: Alchemy's Vite/Astro child loader uses `node:module.registerHooks`, which Bun's fallback runtime lacks; use the locked nixpkgs Instance rather than relying on a host installation. Install the JS workspace's pinned Oxlint and Oxfmt binaries with `bun install --cwd packages --frozen-lockfile`; run `lefthook install` explicitly to enable repository hooks.

Every checkout shares compiled dependencies through sccache, which the devenv shell sets as `RUSTC_WRAPPER` in client-side mode. It uses a daemon of its own on `${XDG_CACHE_HOME:-~/.cache}/organismctl/sccache-<hash>.sock`, one per sccache build so checkouts on different builds never stop each other's daemon, and every daemon shares the disk cache in `organismctl/sccache` beside it. Incremental compilation is off and dependencies build without debug info (`[profile.dev.package."*"]` in `Cargo.toml`), which keeps `target/` near 700 MB. Keep `RUSTC_WRAPPER` set; a second checkout's cold build gets most Rust crates from the cache.

The tree is published, so name no real host, tailnet or Tailscale node ID in it: write placeholders such as `<tailnet>.ts.net` or `<node-id>` (the forge's address is the exception, only in the files `forgeFiles` lists in `packages/alchemy/test/unit/tree.test.ts`). That test checks every tracked file for tailnet names and node IDs; it can't know other host names, so keep those out by review.
