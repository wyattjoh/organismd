# Nix service acceptance

`module-eval.nix` tests the public NixOS interface: disabled/enabled, consumer package/account/directory overrides, ownership conflicts, dependency mismatch, retired settings refusal and cgroup delegation or its explicit opt-out, and firewall opt-in. It runs as a flake check and from ordinary imports, without running the daemon.

`service-vm.nix` is a **strict, separate native Linux/KVM lane** exported as `nixosTests.x86_64-linux.organism`. It boots the installed module using the pinned nixpkgs' latest kernel (currently Landlock ABI 9+), disposable SeaweedFS with writable embedded IAM, runtime-generated credentials, and the packaged runtimes. No production endpoint or secrets are needed. There is no unsupported-kernel skip and no fallback to `sandbox.mode = "none"` or `limits.mode = "none"` for the installed service.

From a clean checkout or unpacked distribution archive:

```sh
# Outer deadline is required; a timeout is incomplete acceptance, not a pass.
timeout 60m nix build .#nixosTests.x86_64-linux.organism-oom --option sandbox true --print-build-logs
# Full installed-service lifecycle (separate from the OOM probe):
timeout 60m nix build .#nixosTests.x86_64-linux.organism --option sandbox true --print-build-logs
```

The test exercises absent credentials, private Unix socket access, unauthenticated TCP rejection without a break-glass token, App creation/Artifact/Commit APIs, Worker serving, Sandbox status/NoNewPrivs, cross-App and API connection denials, native Commit binding restoration and generated-config/unit secret absence. S3/admin credentials and the age identity are generated at guest runtime, not committed or printed; temporary App-token fixtures used by curl appear in the disposable test log.

The dedicated `organism-oom` test runs against the installed `organism.service` and its delegated cgroup v2 subtree. It deploys a disposable App with a 256 MiB automatic Ceiling and checks both leaves’ `memory.max` during a real Roll. It uses the same service and delegation without the full lifecycle guest’s deliberately unavailable Tailscale API. A request retains and dirties buffers; its first streamed response chunk proves the allocator ran. The test requires an increased `oom_kill` counter in the service’s hierarchical `memory.events` (the exited Instance leaf may already be gone), the old Node reporting `exitReason: "oom"` and normal crash backoff, and the same Version serving again from a new PID under the same daemon and Ceiling. No Rust test binary or host cgroup delegation is needed.

The inherited lifecycle subtests retain the installed-service boundary:

- A real one-second Worker request is accepted before stopping, finishes while the Node drains, and every observed Node/network child exits. This respects celld Preserve's roughly two-second HTTP grace; the full Node shutdown bound is not a long-request guarantee.
- An unfinished API request body cannot keep shutdown open past the separate 60s API drain plus bounded child cleanup. A hostile environment-file Node timeout cannot override the module's explicit bound.
- SIGKILL targets **only** the parent; the test checks actual Node and packaged tailscaled PIDs disappear, not merely that the parent exits. A live duplicate and a premature post-crash command both receive the specific Bucket-lease refusal. A nondefault 12s TTL yields a 19s automatic restart delay, after which the Registry restores and both confined Workers serve their recorded Deployments.
- Workers receive their accepted native bindings, and Redacted Alchemy State reads back unchanged after clean stops, crashes and disable/re-enable. Disabling through a guest-only NixOS specialisation preserves every bucket object's key/content digest and the local state archive digest; the test never recreates its Apps for recovery.
- Real packaged tailscaled runs as organismd's child with empty effective capabilities, its private runtime socket and persistent state directory, using userspace networking. An AF_NETLINK socket is opened under the unit's actual restrictions before startup. A guest-local **refusing** OAuth endpoint deliberately leaves tailscaled at `NeedsLogin`; no real OAuth credentials, host Tailscale service, tailnet join or policy changes are involved.

This last check proves binary/hardening compatibility and lease-bound process lifecycle, **not** successful tailnet routing. Existing `tests/tailscale.rs` uses the deterministic managed-network harness to separately cover version refusal, join/restart, lease fencing, Service restoration and drain-before-unadvertise ordering. It is preserved in the application CI lane; `nix/**` changes select that lane in full. Native implementation acceptance also runs this suite with strict Landlock and disposable test-only MinIO, with no skipped tests. MinIO protocol evidence does not replace the real SeaweedFS/Prefix confinement VM.

SeaweedFS is deliberately test-only infrastructure; the service module never provisions it. Other host storage planes, UID firewall fences and real managed-network policy remain downstream acceptance gates.

This lane is separate from rootless container CI: KVM and a native Nix sandbox are required acceptance facilities, not implied by a successful container package job. Adding the OOM subtest does not schedule it in Forgejo CI. `nix flake check` does not execute `nixosTests`. Record the exact source revision/archive hash, native sandbox evidence and VM derivation/result with the ticket. Evaluation of the VM derivation or Python script is **not** a VM pass.

The installed-service test and module live entirely under `nix/`, already included recursively by the distribution archive allowlist. They need no Rust harness or extra external fixtures. The separate existing protocol suite needs its normal `tests/` harness/fixtures and Bun; it is not added to the production Rust build or required distribution archive. The Rust production source filter intentionally does not copy NixOS test infrastructure into the Rust build source.

`module-eval.nix` additionally rejects shutdown bounds that truncate configured Node/managed-network drains, checks default and custom-TTL restart delays, and keeps the Node budget separate from a service memory cap. Fixed UDP remains opt-in: a configured managed port alone opens nothing, zero/absent opt-in ports are refused, and even an explicitly configured TCP API never opens a TCP firewall port. These checks run in `nix flake check`, including the always-running Nix-only CI job. The strict KVM lane remains a separate required native acceptance command, not something rootless container CI can silently skip or claim to have run.
