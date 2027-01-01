# Nix packages

The distribution flake targets **x86_64-linux only**. Other workerd release assets do not establish organismctl or daemon support on those platforms. A daemon additionally needs the kernel, storage, credentials and Sandbox prerequisites in the [operator guide](operating.md#run-it-from-this-repository). A successful package/version check is not a real-Instance or service-isolation acceptance test.

## Build and run

From a checkout or unpacked source release on x86_64-linux:

```sh
nix build .#organismctl        # also the default package
nix run . -- --version       # also apps.x86_64-linux.organismctl
nix build .#workerd
nix flake check --print-build-logs --option sandbox true
nix fmt
```

The flake locks only public nixpkgs. It does not enter devenv, fetch private development inputs or reference submodules, build the console, install JavaScript dependencies, or start a store. Rust crates are pinned by Cargo.lock. The package supplies system AWS-LC and pkg-config for consumer Cargo hooks that require `AWS_LC_SYS_USE_SYSTEM=1`; CMake and Perl remain available for consumers whose hooks allow the vendored crypto build. The package runs the Rust binary's unit tests, including its compile-time container fixture. During checks, `SSL_CERT_FILE` explicitly names the consumer package set's `cacert` bundle: the sandbox has no host trust store, and HTTP clients load roots even for loopback HTTP fakes. This check-local environment does not wrap the installed binary or change the daemon's runtime trust policy. The existing application/integration CI lane remains separate and unchanged.

`checks.x86_64-linux` contains the Rust package, an ordinary-import package build, export-contract evaluation, and a check executing **both installed binaries** with exact expected version output. These package checks do not require Landlock ABI 9; the unit tests retain their existing conditional Landlock coverage and ignored host-only test. Real-Instance Sandbox acceptance belongs to the service test lane, not this package check.

Upstream CI runs the distribution job on every push to main that changes more than documentation, and on a pull request that changes one of its inputs (including Nix-only changes), against a clean unpacked archive without `.git`. Its isolation boundary is the existing **rootless Podman job container**, with Nix explicitly configured `sandbox = false`. An undeclared-file probe established that this runner's single-user Nix did not enforce filesystem isolation even when configured `sandbox = true`; a flag is not isolation evidence. Container CI checks source/build closure and installed outputs, but is **not Nix-sandboxed acceptance**. The aggregate `ci-complete` gate requires this lane whenever it runs, as well as existing application tests, and accepts only the deliberate skip.

The approved execution split additionally requires **strict native sandboxed acceptance on a NixOS host for this implementation**, against the exact committed clean-source archive, including every exported package check and installed version output. Record the source commit, actual sandbox isolation evidence, command and complete results separately from container CI. Later service tickets also require the real-Instance NixOS VM acceptance; a package/version check does not replace it. No privileged containers, host Nix daemon sockets or runner infrastructure changes are part of this package lane.

## Ordinary imports

The same relocatable package definition works with the consumer's package set, without an overlay or flake-specific arguments:

```nix
let
  # source is a hash-pinned, unpacked source release, supplied by the consumer.
  organismctl = pkgs.callPackage "${source}/nix/package.nix" {
    # Optional full revision from the source-release producer, not a Git lookup.
    sourceRevision = "<full-source-commit>";
  };
in
{
  environment.systemPackages = [ organismctl organismctl.workerd ];
}
```

`organismctl.workerd` is the runtime derivation. The workerd package version is pinned once in `src/workerd-version`; Nix packaging and organismd's startup check both read it. Since workerd's binary reports its release date (`2026-12-29`) rather than its npm semver (`1.20261229.1`), the check compares that date derived from the pin. Both flake and devenv reuse `nix/workerd.nix`, which packages a hash-pinned binary for each platform: on macOS Cloudflare's own from npm, on Linux our build of the same release with one patch, from organismd's GitHub releases, with autoPatchelf applied. The workerd package is available as `.#workerd`, and the NixOS service puts it on PATH.

For an interactive shell, make both packages available:

```sh
nix shell .#organismctl .#workerd
organismctl --version
workerd --version
# With operator-provided config and runtime credentials:
organismctl daemon --config /path/to/organism.jsonc
```

This package does not provision a bucket, credentials, system account, service, network policy or optional managed-network binaries. Never put secret values in package arguments or Nix-generated configuration.

## NixOS service

Import `nixosModules.organism` from the flake, or `nix/module.nix` from an unpacked release. [Install a host](https://organismd.dev/docs/install#nixos) has a working configuration. Create the bucket and the credential files first, and pass their paths as strings, so that no secret enters the Nix store.

The module runs `organism.service` as the user `organism`, with its data in `/var/lib/organism` and its socket at `/run/organism/organismd.sock`. It opens no TCP port. The `operate-organism` skill's [NixOS reference](../skills/operate-organism/references/nixos.md) covers ownership, hardening, and stop and restart behavior.

Module evaluation runs in `checks.x86_64-linux.module-eval`. The separate mandatory real-Instance Linux/KVM command and exact coverage are documented in [service acceptance](../nix/tests/README.md); static evaluation and package checks do not establish that acceptance.

## Source identity and updates

Cargo's version (and `organismctl --version`) is not a source revision: several source snapshots can share it. Packaging leaves that runtime interface unchanged. The installed `nix-support/source-info.json` records the Cargo version, workerd version (`workerdVersion`), filtered Nix source path, and optional revision. The flake supplies its clean or dirty Git revision when available; ordinary imports and archives default to JSON `null`, rather than inventing a commit. Release producers should pass the archive's verified full revision explicitly.

Inspect the package's metadata before building:

```sh
nix eval .#packages.x86_64-linux.organismctl.sourceInfo --json
nix eval .#packages.x86_64-linux.organismctl.workerd.version --raw
```

Retain the source archive hash or flake lock/revision along with the installed source-info record. The filtered source path identifies build content, not the entire release archive; optional revision metadata is a producer claim, not cryptographic verification of an archive. A dirty Git revision identifies a dirty checkout, not its exact edits. Nix's content-addressed source path and an archived-source hash distinguish such content.

To update nixpkgs, run `nix flake update nixpkgs`, then run the sandboxed Linux checks. To update workerd, follow the pin procedure in [the workerd version rule](../.claude/rules/workerd-version.md). workerd is a fixed-hash repackaging of a **release binary**, with `binaryNativeCode` provenance: Cloudflare's unmodified one from npm on macOS, and on Linux the one that `nix/workerd-build.sh` makes from Cloudflare's source and `nix/workerd-connect-tls.patch`. Neither is a reproducible source build of workerd or V8.

Source-release consumers can continue distributing a deterministic, hash-pinned archive. Its closure must include `Cargo.toml`, `Cargo.lock`, `build.rs`, `src/`, `nix/`, `flake.nix`, and `flake.lock`; keep any consumer archive allowlist and dirty-source guard in sync with future imports/fixtures. This work does not change any consumer's archive producer or activate its service.
