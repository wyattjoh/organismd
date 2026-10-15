# Nix packages

The distribution flake targets **x86_64-linux only**. Other celld release assets do not establish organismctl or daemon support on those platforms. A daemon additionally needs the kernel, storage, credentials and Sandbox prerequisites in the [operator guide](../README.md#run-an-organism). A successful package/version check is not a real-Node or service-isolation acceptance test.

## Build and run

From a checkout or unpacked source release on x86_64-linux:

```sh
nix build .#organismctl        # also the default package
nix run . -- --version       # also apps.x86_64-linux.organismctl
nix build .#celld
nix flake check --print-build-logs --option sandbox true
nix fmt
```

The flake locks only public nixpkgs. It does not enter devenv, fetch private development inputs or reference submodules, build the console, install JavaScript dependencies, or start a store. Rust crates are pinned by Cargo.lock; CMake and Perl build the native crypto dependency. The package runs the Rust binary's unit tests, including its compile-time container fixture. During checks, `SSL_CERT_FILE` explicitly names the consumer package set's `cacert` bundle: the sandbox has no host trust store, and HTTP clients load roots even for loopback HTTP fakes. This check-local environment does not wrap the installed binary or change the daemon's runtime trust policy. The existing application/integration CI lane remains separate and unchanged.

`checks.x86_64-linux` contains the Rust package, an ordinary-import package build, export-contract evaluation, and a check executing **both installed binaries** with exact expected version output. These package checks do not require Landlock ABI 9; the unit tests retain their existing conditional Landlock coverage and ignored host-only test. Real-Node Sandbox acceptance belongs to the service test lane, not this package check.

Upstream CI always runs the distribution job, even for Nix-only changes, against a clean unpacked archive without `.git`. Its isolation boundary is the existing **rootless Podman job container**, with Nix explicitly configured `sandbox = false`. An undeclared-file probe established that this runner's single-user Nix did not enforce filesystem isolation even when configured `sandbox = true`; a flag is not isolation evidence. Container CI checks source/build closure and installed outputs, but is **not Nix-sandboxed acceptance**. The aggregate `ci-complete` gate requires this lane as well as existing application tests.

The approved execution split additionally requires **strict native sandboxed acceptance on Strix for this implementation**, against the exact committed clean-source archive, including every exported package check and installed version output. Record the source commit, actual sandbox isolation evidence, command and complete results separately from container CI. Later service tickets also require the real-Node NixOS VM acceptance; a package/version check does not replace it. No privileged containers, host Nix daemon sockets or runner infrastructure changes are part of this package lane.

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
  environment.systemPackages = [ organismctl organismctl.celld ];
}
```

`organismctl.celld` is the matching stock runtime derivation, preserving the existing downstream passthru interface. Read `organismctl.celld.version` for generated daemon configuration instead of maintaining another pin. Both flake and devenv reuse `nix/celld.nix`. The package deliberately does **not** wrap PATH: a service or shell supplies the selected celld, so an explicit runtime override cannot be silently shadowed by a wrapper. organismd still refuses an incompatible `celld version` at startup.

For an interactive shell, make both packages available:

```sh
nix shell .#organismctl .#celld
organismctl --version
celld version
# With operator-provided config and runtime credentials:
organismctl daemon --config /path/to/organism.jsonc
```

This package does not provision a bucket, credentials, system account, service, network policy or optional managed-network binaries. Never put secret values in package arguments or Nix-generated configuration.

## Source identity and updates

Cargo's version (and `organismctl --version`) is not a source revision: several source snapshots can share it. Packaging leaves that runtime interface unchanged. The installed `nix-support/source-info.json` records the Cargo version, selected celld version, filtered Nix source path, and optional revision. The flake supplies its clean or dirty Git revision when available; ordinary imports and archives default to JSON `null`, rather than inventing a commit. Release producers should pass the archive's verified full revision explicitly.

Inspect the package's metadata before building:

```sh
nix eval .#packages.x86_64-linux.organismctl.sourceInfo --json
nix eval .#packages.x86_64-linux.organismctl.celld.version --raw
```

Retain the source archive hash or flake lock/revision along with the installed source-info record. The filtered source path identifies build content, not the entire release archive; optional revision metadata is a producer claim, not cryptographic verification of an archive. A dirty Git revision identifies a dirty checkout, not its exact edits. Nix's content-addressed source path and an archived-source hash distinguish such content.

To update nixpkgs, run `nix flake update nixpkgs`, then run the sandboxed Linux checks. To update celld, follow the synchronized pin procedure in [the celld rule](../.claude/rules/celld-version.md). celld is a fixed-hash repackaging of an unmodified upstream **release binary**, with `binaryNativeCode` provenance; this is not a reproducible source build of celld or V8.

The private repository's access policy is unchanged. A flake does not grant consumers repository credentials. Source-release consumers can continue distributing a deterministic, hash-pinned archive. Its closure must include `Cargo.toml`, `Cargo.lock`, `src/`, `nix/`, `flake.nix`, `flake.lock`, and `tests/fixtures/container-rules.json`; keep any consumer archive allowlist and dirty-source guard in sync with future imports/fixtures. This work does not change Strix's archive producer or activate its service.
