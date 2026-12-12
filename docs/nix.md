# Nix packages

The distribution flake targets **x86_64-linux only**. Other celld release assets do not establish organismctl or daemon support on those platforms. A daemon additionally needs the kernel, storage, credentials and Sandbox prerequisites in the [operator guide](../README.md#run-an-organism). A successful package/version check is not a real-Node or service-isolation acceptance test.

## Build and run

From a checkout or unpacked source release on x86_64-linux:

```sh
nix build .#organismctl        # also the default package
nix run . -- --version       # also apps.x86_64-linux.organismctl
nix build .#celld
nix build .#workerd
nix flake check --print-build-logs --option sandbox true
nix fmt
```

The flake locks only public nixpkgs. It does not enter devenv, fetch private development inputs or reference submodules, build the console, install JavaScript dependencies, or start a store. Rust crates are pinned by Cargo.lock. The package supplies system AWS-LC and pkg-config for consumer Cargo hooks that require `AWS_LC_SYS_USE_SYSTEM=1`; CMake and Perl remain available for consumers whose hooks allow the vendored crypto build. The package runs the Rust binary's unit tests, including its compile-time container fixture. During checks, `SSL_CERT_FILE` explicitly names the consumer package set's `cacert` bundle: the sandbox has no host trust store, and HTTP clients load roots even for loopback HTTP fakes. This check-local environment does not wrap the installed binary or change the daemon's runtime trust policy. The existing application/integration CI lane remains separate and unchanged.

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

`organismctl.celld` and `organismctl.workerd` are the runtime derivations. The celld passthru remains during the migration so the existing integration suite keeps running. The workerd package version is pinned once in `src/workerd-version`; Nix packaging and organismd's startup check both read it. Since workerd's binary reports its release date (`2026-11-17`) rather than its npm semver (`1.20261117.1`), the check compares that date derived from the pin. Both flake and devenv reuse `nix/celld.nix` and `nix/workerd.nix`; the latter packages Cloudflare's hash-pinned per-platform npm binary and applies autoPatchelf on Linux. The workerd package is available as `.#workerd`, and the NixOS service puts it on PATH.

For an interactive shell, make both packages available:

```sh
nix shell .#organismctl .#celld .#workerd
organismctl --version
celld version
workerd --version
# With operator-provided config and runtime credentials:
organismctl daemon --config /path/to/organism.jsonc
```

This package does not provision a bucket, credentials, system account, service, network policy or optional managed-network binaries. Never put secret values in package arguments or Nix-generated configuration.

## NixOS service

Import `nixosModules.organism` (also `nixosModules.default`) or the same ordinary module from an unpacked release. The module uses the **consumer's** `pkgs`, without an overlay or flake-specific arguments:

```nix
{ pkgs, ... }:
{
  imports = [ "${source}/nix/module.nix" ];
  services.organism = {
    enable = true;
    # Optional: the exact package imported from the same source archive.
    package = pkgs.callPackage "${source}/nix/package.nix" { };
    environmentFiles = [ "/run/credentials/organism-s3.env" ];
    secretsIdentityEncryptedFile = "/etc/credstore.encrypted/organism-secrets-identity";
    settings = {
      bucket = "existing-organism-bucket";
      endpoint = "https://s3.example.net";
      region = "us-east-1";
      budget.memoryMb = 8192;
      secrets = { }; # Read the systemd credential provisioned above.
      # Deliberate storage policy, not implicitly selected by this module.
      storageCredentials = { mode = "prefix"; backend = "seaweedfs"; };
    };
  };
}
```

`source` above is the consumer's hash-pinned unpacked source, not a private fetch performed by the module. Provision the existing bucket, compatible storage/admin identity and runtime credential files **separately** before starting `organism.service`. S3 uses the current `AWS_ACCESS_KEY_ID`, `AWS_SECRET_ACCESS_KEY` and optional `AWS_SESSION_TOKEN` environment contract; managed Tailscale uses `ORGANISM_TAILSCALE_CLIENT_SECRET`. `EnvironmentFile` supplies these variables. Loading a systemd credential does **not** export environment variables. Pass runtime string paths, never Nix path literals or secret values that would enter the world-readable store.

For sealed Commit bindings and State, set `settings.secrets = { };` and configure the systemd credential `organism-secrets-identity`: use either `secretsIdentityFile` (`LoadCredential`) or `secretsIdentityEncryptedFile` (`LoadCredentialEncrypted`), not both. Externally provisioned systemd credentials can also be added to the unit. `settings.secrets.identityFile` is rejected to keep one authority; the obsolete `ORGANISM_SECRETS_IDENTITY` environment transport is removed by the unit, and the daemon still rejects that transport when run directly. The TCP API is optional (`settings.api.listen`); stored scoped tokens work without setting a new break-glass `ORGANISM_API_TOKEN`.

### Ownership and host policy

The stable unit/account defaults are `organism.service`, user/group `organism`, `/var/lib/organism`, `/run/organism`, and `/run/organism/organismd.sock`. Set `uid`/`gid` for a fixed host identity (Strix uses 972); otherwise NixOS allocates them. `stateDirectory` and `runtimeDirectory` customize the directory **names** under `/var/lib` and `/run`. `socketPath` may choose a filename directly inside that runtime directory. Both directories are mode 0700; the daemon enforces a private mode-0600 socket. Disabling the service never deletes its persistent state or external bucket.

`settings` is extensible JSON with typed unit-coupled fields. The default `settings.dataDir`, `settings.api.socket` and `settings.celld.version` derive from module paths and selected runtime. Conflicting values fail module assertions rather than silently disagreeing with the unit. `celldPackage` defaults to `package.celld`; explicit compatible runtime overrides must preserve its version. The daemon also checks the actual runtime binary at startup. Rust remains authoritative for all other settings and credential/kernel validation; evaluation never starts a daemon or takes a Bucket lease.

Landlock is fail-closed by default and needs **ABI 9 or newer plus an enabled Landlock LSM**. The module does not replace the host kernel or silently disable confinement. Container engines and weaker Sandbox policy are never provisioned. `sandbox.apiApps` grants, `sandbox.readPaths`, storage credential mode and all application settings are explicit operator policy. A fresh install must set `storageCredentials`: with it unset and no App in the Registry, the daemon refuses to start, naming the choices. Unset on an Organism that already has Apps keeps the warning-bearing shared mode; select prefix credentials intentionally with a compatible backend/admin key.

The unit supplies a CA bundle, selected celld and packaged workerd on PATH. Add optional child tools through `extraPackages` (for example `pkgs.tailscale` >=1.98.9 for managed Tailscale). organismd owns managed tailscaled's lease-bound lifecycle; the module does not enable or reuse the host Tailscale service. No API/Node TCP ports open automatically. `openTailscaleFirewall = true` opens **only** the explicit nonzero `settings.tailscale.port` UDP port; host interfaces, UID fences, egress, sidecars, grants, media-proxy exceptions, storage provisioning and backups remain downstream.

The foreground unit uses empty capabilities, strict filesystem protection, private temporary/device namespaces and compatible syscall/address-family restrictions. V8 executable mappings and `@pkey` remain allowed, as do Landlock and `AF_NETLINK` for managed tailscaled. Do not add `MemoryDenyWriteExecute=true` through a shared hardening layer. There is no service memory cap equal to the Instance budget: Rolls and daemon/network overhead require extra headroom. In the default `limits.mode = "cgroup"`, preserve `Delegate`, `DelegateSubgroup = "organismd"`, and `OOMPolicy = "continue"` so Instance cgroups can enforce their own Ceilings without stopping the daemon. `limits.mode = "none"` disables delegation and restores `ProtectControlGroups`. Extend `systemd.services.organism` for host ordering and policy using normal NixOS merging; extensions must preserve these contracts.

### Stop, failure and recovery

Shutdown uses foreground execution and `KillMode=mixed`: SIGTERM asks organismd to finish API requests (up to 60s), then concurrently drain its Nodes, then drain/stop managed Tailscale (up to 20s) and stop public children (a conservative 20s allowance). Systemd ultimately cleans the **whole cgroup**, not just the parent PID. Parent death is not itself evidence that managed network children exited; systemd may clean them immediately after a main-process failure, rather than waiting out the stop deadline.

`nodeDrainTimeoutMs` defaults to 40000 and owns the runtime's `CELLD_SHUTDOWN_TOTAL_MS`, including over an `EnvironmentFile` value. The unit execs through `env` without introducing a supervising shell. The Node allowance includes the operator shutdown request (2s) and the daemon's extra grace (5s). `shutdownTimeoutSeconds` defaults to the greater of 180s or the computed drain allowance; evaluation rejects a smaller value than `60 + ceil(nodeDrainTimeoutMs / 1000) + 7 + 20 + 20 + 15` seconds. The last 15s is scheduling/lease/I/O headroom, not a promise that an unavailable external store always responds within it. For example, a 120000ms Node bound needs at least 242s. Do not bypass these options by overriding `ExecStart` or `TimeoutStopSec` independently.

The Node's full drain bound is **not** an HTTP request grace guarantee: celld 0.6.3 Preserve shutdown gives accepted HTTP requests up to roughly two seconds and may cut longer requests. A Bucket-lease fence at any step cancels draining and kills Nodes/network children immediately. No application runtime behavior is changed by the module.

`RestartSec` derives from `settings.lease.ttlSeconds` plus its rounded-up one-sixth takeover margin and five seconds of headroom (40s for the 30s default). This is an automatic **on-failure** delay after cgroup cleanup, not a block on manual `systemctl start`. Rust refuses duplicate or premature ownership while the Bucket lease can still be live; a clean shutdown releases it, while a crash leaves it to expire. Hosts sharing a Bucket must keep clocks within the TTL's one-sixth skew margin. `active` alone does not prove Registry restoration or Node readiness: check API status and serving Apps.

Restart/disable do not delete the Registry, Prefixes, sealed Commit sets, sealed Alchemy State, or local managed-Tailscale identity. The module has no destructive activation/disable hook and does not declaratively recreate Apps or mint API tokens. Preserve the external bucket, original age identity and local state directory on update or recovery; disabling a unit is not an App delete or a backup. Node allocation budget is not `MemoryMax`: Rolls temporarily overlap Nodes, and daemon/network processes require additional memory.

Module evaluation runs in `checks.x86_64-linux.module-eval`. The separate mandatory real-Node Linux/KVM command and exact coverage are documented in [service acceptance](../nix/tests/README.md); static evaluation and package checks do not establish that acceptance.

## Source identity and updates

Cargo's version (and `organismctl --version`) is not a source revision: several source snapshots can share it. Packaging leaves that runtime interface unchanged. The installed `nix-support/source-info.json` records the Cargo version, selected celld version, filtered Nix source path, and optional revision. The flake supplies its clean or dirty Git revision when available; ordinary imports and archives default to JSON `null`, rather than inventing a commit. Release producers should pass the archive's verified full revision explicitly.

Inspect the package's metadata before building:

```sh
nix eval .#packages.x86_64-linux.organismctl.sourceInfo --json
nix eval .#packages.x86_64-linux.organismctl.celld.version --raw
```

Retain the source archive hash or flake lock/revision along with the installed source-info record. The filtered source path identifies build content, not the entire release archive; optional revision metadata is a producer claim, not cryptographic verification of an archive. A dirty Git revision identifies a dirty checkout, not its exact edits. Nix's content-addressed source path and an archived-source hash distinguish such content.

To update nixpkgs, run `nix flake update nixpkgs`, then run the sandboxed Linux checks. To update celld, follow the synchronized pin procedure in [the celld rule](../.claude/rules/celld-version.md). celld is a fixed-hash repackaging of an unmodified upstream **release binary**, with `binaryNativeCode` provenance; this is not a reproducible source build of celld or V8.

The private repository's access policy is unchanged. A flake does not grant consumers repository credentials. Source-release consumers can continue distributing a deterministic, hash-pinned archive. Its closure must include `Cargo.toml`, `Cargo.lock`, `build.rs`, `src/`, `nix/`, `flake.nix`, `flake.lock`, and `tests/fixtures/container-rules.json`; keep any consumer archive allowlist and dirty-source guard in sync with future imports/fixtures. This work does not change Strix's archive producer or activate its service.
