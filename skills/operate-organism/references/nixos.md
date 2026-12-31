# NixOS service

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

For sealed App secrets and State, set `settings.secrets = { };` and configure the systemd credential `organism-secrets-identity`: use either `secretsIdentityFile` (`LoadCredential`) or `secretsIdentityEncryptedFile` (`LoadCredentialEncrypted`), not both. Externally provisioned systemd credentials can also be added to the unit. `settings.secrets.identityFile` is rejected to keep one authority; the obsolete `ORGANISM_SECRETS_IDENTITY` environment transport is removed by the unit, and the daemon still rejects that transport when run directly. The TCP API is optional (`settings.api.listen`); stored scoped tokens work without setting a new break-glass `ORGANISM_API_TOKEN`.

## Ownership and host policy

The stable unit/account defaults are `organism.service`, user/group `organism`, `/var/lib/organism`, `/run/organism`, and `/run/organism/organismd.sock`. Set `uid`/`gid` for a fixed host identity (for example one already owning the state directory); otherwise NixOS allocates them. `stateDirectory` and `runtimeDirectory` customize the directory **names** under `/var/lib` and `/run`. `socketPath` may choose a filename directly inside that runtime directory. Both directories are mode 0700; the daemon enforces a private mode-0600 socket. Disabling the service never deletes its persistent state or external bucket.

`settings` is extensible JSON with typed unit-coupled fields. The default `settings.dataDir` and `settings.api.socket` derive from module paths. Conflicting values fail module assertions rather than silently disagreeing with the unit. `settings.celld` is retired and refused; the unit runs the package's pinned workerd, and the daemon also checks the actual runtime binary at startup. Rust remains authoritative for all other settings and credential/kernel validation; evaluation never starts a daemon or takes a Bucket lease.

Landlock is fail-closed by default and needs **ABI 9 or newer plus an enabled Landlock LSM**. The module does not replace the host kernel or silently disable confinement. Container engines and weaker Sandbox policy are never provisioned. `sandbox.apiApps` grants, `sandbox.readPaths`, storage credential mode and all application settings are explicit operator policy. A fresh install must set `storageCredentials`: with it unset and no App in the Registry, the daemon refuses to start, naming the choices. Unset on an Organism that already has Apps keeps the warning-bearing shared mode; select prefix credentials intentionally with a compatible backend/admin key.

The unit supplies a CA bundle, packaged workerd on PATH. Add optional child tools through `extraPackages` (for example `pkgs.tailscale` >=1.98.9 for managed Tailscale). organismd owns managed tailscaled's lease-bound lifecycle; the module does not enable or reuse the host Tailscale service. No API/Instance TCP ports open automatically. `openTailscaleFirewall = true` opens **only** the explicit nonzero `settings.tailscale.port` UDP port; host interfaces, UID fences, egress, sidecars, grants, media-proxy exceptions, storage provisioning and backups remain downstream.

The foreground unit uses empty capabilities, strict filesystem protection, private temporary/device namespaces and compatible syscall/address-family restrictions. V8 executable mappings and `@pkey` remain allowed, as do Landlock and `AF_NETLINK` for managed tailscaled. Do not add `MemoryDenyWriteExecute=true` through a shared hardening layer. There is no service memory cap equal to the Instance budget: Rolls and daemon/network overhead require extra headroom. In the default `limits.mode = "cgroup"`, preserve `Delegate`, `DelegateSubgroup = "organismd"`, and `OOMPolicy = "continue"` so Instance cgroups can enforce their own Ceilings without stopping the daemon. `limits.mode = "none"` disables delegation and restores `ProtectControlGroups`. Extend `systemd.services.organism` for host ordering and policy using normal NixOS merging; extensions must preserve these contracts.

## Stop, failure and recovery

Shutdown uses foreground execution and `KillMode=mixed`: SIGTERM asks organismd to finish API requests (up to 60s), then concurrently stop its Instances (SIGTERM, then a 10s kill deadline each, then up to 2s for whatever they started to exit), then drain/stop managed Tailscale (up to 20s) and stop public children (a conservative 20s allowance). Systemd ultimately cleans the **whole cgroup**, not just the parent PID. Parent death is not itself evidence that managed network children exited; systemd may clean them immediately after a main-process failure, rather than waiting out the stop deadline.

`shutdownTimeoutSeconds` defaults to the greater of 180s or the computed allowance; evaluation rejects a smaller value than `60 + 10 + 7 + 20 + 20 + 15` (132) seconds, which `module-eval.nix` pins. The last 15s, which covers those 2s, is scheduling/lease/I/O headroom, not a promise that an unavailable external store always responds within it. Do not bypass this option by overriding `ExecStart` or `TimeoutStopSec` independently.

A stopping Instance gets SIGTERM and the launcher's fixed 10s `STOP_TIMEOUT` before a kill: this is not an HTTP request grace guarantee for long requests. A Bucket-lease fence at any step cancels draining and kills Instances/network children immediately. No application runtime behavior is changed by the module.

`RestartSec` derives from `settings.lease.ttlSeconds` plus its rounded-up one-sixth takeover margin and five seconds of headroom (40s for the 30s default). This is an automatic **on-failure** delay after cgroup cleanup, not a block on manual `systemctl start`. Rust refuses duplicate or premature ownership while the Bucket lease can still be live; a clean shutdown releases it, while a crash leaves it to expire. Hosts sharing a Bucket must keep clocks within the TTL's one-sixth skew margin. `active` alone does not prove Registry restoration or Instance readiness: check API status and serving Apps.

Restart/disable do not delete the Registry, Prefixes, sealed App secrets, sealed Alchemy State, or local managed-Tailscale identity. The module has no destructive activation/disable hook and does not declaratively recreate Apps or mint API tokens. Preserve the external bucket, original age identity and local state directory on update or recovery; disabling a unit is not an App delete or a backup. Instance allocation budget is not `MemoryMax`: Rolls temporarily overlap Instances, and daemon/network processes require additional memory.
