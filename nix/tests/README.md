# Nix service acceptance

`module-eval.nix` tests the public NixOS interface: disabled/enabled, consumer package/account/directory overrides, ownership conflicts, dependency mismatch, and firewall opt-in. It runs as a flake check and from ordinary imports, without running the daemon.

`service-vm.nix` is a **strict, separate native Linux/KVM lane** exported as `nixosTests.x86_64-linux.organism`. It boots the installed module using the pinned nixpkgs' latest kernel (currently Landlock ABI 9+), disposable SeaweedFS with writable embedded IAM, runtime-generated credentials, and the real packaged celld. No production endpoint or secrets are needed. There is no unsupported-kernel skip and no fallback to `sandbox.mode = "none"`.

From a clean checkout or unpacked distribution archive:

```sh
# Outer deadline is required; a timeout is incomplete acceptance, not a pass.
timeout 60m nix build .#nixosTests.x86_64-linux.organism --option sandbox true --print-build-logs
```

The test exercises absent credentials, private Unix socket access, unauthenticated TCP rejection without a break-glass token, App creation/Artifact/Commit APIs, Worker serving, Sandbox status/NoNewPrivs, cross-App and API connection denials, broker reachability, generated-config/unit secret absence, and clean stop/restart retaining Registry and Deployments. Runtime fixture credential values are neither committed nor printed. SeaweedFS is deliberately test-only infrastructure; the service module never provisions it. Other host storage planes, UID firewall fences and real managed-network policy remain downstream acceptance gates.

This lane is separate from rootless container CI: KVM and a native Nix sandbox are required acceptance facilities, not implied by a successful container package job. `nix flake check` does not execute `nixosTests`. Record the exact source revision/archive hash, native sandbox evidence and VM derivation/result with the ticket. Evaluation of the VM derivation or Python script is **not** a VM pass.

The test and module live entirely under `nix/`, already included recursively by the distribution archive allowlist. They need no Rust harness or extra external fixtures. The Rust production source filter intentionally does not copy NixOS test infrastructure into the Rust build source. Later lifecycle/managed-network acceptance can extend this installed-service seam rather than mocking private unit helpers.
