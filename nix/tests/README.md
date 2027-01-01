# Nix service acceptance

`module-eval.nix` tests the public NixOS interface: disabled/enabled, consumer package/account/directory overrides, ownership conflicts, dependency mismatch, retired settings refusal and cgroup delegation or its explicit opt-out, and firewall opt-in. It runs as a flake check and from ordinary imports, without running the daemon.

`service-vm.nix` is a **strict, separate native Linux/KVM lane** exported as `nixosTests.x86_64-linux.organism`. It boots the installed module using the pinned nixpkgs' latest kernel (currently Landlock ABI 9+), disposable SeaweedFS with writable embedded IAM, runtime-generated credentials, and the packaged runtimes. No production endpoint or secrets are needed. There is no unsupported-kernel skip and no fallback to `sandbox.mode = "none"` or `limits.mode = "none"` for the installed service.

From a clean checkout or unpacked distribution archive:

```sh
# Outer deadline is required; a timeout is incomplete acceptance, not a pass.
timeout 60m nix build .#nixosTests.x86_64-linux.organism --option sandbox true --print-build-logs
```

The test exercises absent credentials, the systemd credential's owner and mode, refusal of a group-readable `secrets.identityFile`, private Unix socket access, unauthenticated TCP rejection without a break-glass token, App creation/Artifact/Commit APIs, Worker serving, Sandbox status/NoNewPrivs, cross-App and API connection denials, App secret restoration and generated-config/unit secret absence. S3/admin credentials and the age identity are generated at guest runtime, not committed or printed.

Lifecycle acceptance extends that same installed-service boundary:

- A real one-second Worker request is accepted before stopping, finishes while the Instance stops, and every observed Instance/network child exits. The Instance stop bound is not a long-request guarantee.
- An unfinished API request body cannot keep shutdown open past the separate 60s API drain plus bounded child cleanup. A hostile environment-file timeout cannot override the module's explicit bound.
- SIGKILL targets **only** the parent; the test checks actual Instance and packaged tailscaled PIDs disappear, not merely that the parent exits. A live duplicate and a premature post-crash command both receive the specific Bucket-lease refusal. A nondefault 12s TTL yields a 19s automatic restart delay, after which the Registry restores and both confined Workers serve their recorded Commits.
- Workers receive their accepted App secret bindings, and Redacted Alchemy State reads back unchanged after clean stops, crashes and disable/re-enable. Disabling through a guest-only NixOS specialisation preserves every bucket object's key/content digest and the local state archive digest; the test never recreates its Apps for recovery.
- Real packaged tailscaled runs as organismd's child with empty effective capabilities, its private runtime socket and persistent state directory, using userspace networking. An AF_NETLINK socket is opened under the unit's actual restrictions before startup. A guest-local **refusing** OAuth endpoint deliberately leaves tailscaled at `NeedsLogin`; no real OAuth credentials, host Tailscale service, tailnet join or policy changes are involved.

This last check proves binary/hardening compatibility and lease-bound process lifecycle, **not** successful tailnet routing. Existing `tests/tailscale.rs` uses the deterministic managed-network harness to separately cover version refusal, join/restart, lease fencing, Service restoration and drain-before-unadvertise ordering. It is preserved in the application CI lane; `nix/**` changes select that lane in full. Native implementation acceptance also runs this suite with strict Landlock and disposable test-only SeaweedFS, with no skipped tests; this does not replace the real-Instance Prefix confinement VM.

## The machine for the Rust tests

`sandbox-vm.nix`, exported as `nixosTests.x86_64-linux.sandbox-vm`, is no test: it is the machine `sandbox-vm.sh` runs the repository's Rust test binaries in, on a host whose kernel lacks Landlock ABI 9 (see [CI](../../docs/ci.md#the-sandbox-tests)). It installs no Organism module, and the tests start organismd themselves.

- The host builds the binaries in the devenv shell. The machine mounts the host's Nix store and the checkout read-only, the checkout at its own path since the binaries hold absolute paths into it.
- `sandbox-vm.sh` passes the machine `PATH`, the variables `ORGANISM_TEST_*` and `ORGANISM_REQUIRE_*` and what it sets itself, never the whole environment.
- `sandbox-vm-guest.sh` runs in the machine as an unprivileged user, in a delegated cgroup, and starts the SeaweedFS that `devenv.nix` configures. It runs every binary even after one failed, and the tests in each one at a time, but for `tailscale`, whose tests mostly wait and run four at a time.
- The result comes back through a virtio port. A machine that crashes, hangs past `ORGANISM_VM_TIMEOUT` (60m) or powers off early leaves none, and the script fails.

SeaweedFS is deliberately test-only infrastructure; the service module never provisions it. Other host storage planes, UID firewall fences and real managed-network policy remain downstream acceptance gates.

This lane is separate from rootless container CI: KVM and a native Nix sandbox are required acceptance facilities, not implied by a successful container package job. `nix flake check` does not execute `nixosTests`. Record the exact source revision/archive hash, native sandbox evidence and VM derivation/result with the ticket. Evaluation of the VM derivation or Python script is **not** a VM pass.

The installed-service test and module live entirely under `nix/`, already included recursively by the distribution archive allowlist. They need no Rust harness or extra external fixtures. The separate existing protocol suite needs its normal `tests/` harness/fixtures and Bun; it is not added to the production Rust build or required distribution archive. The Rust production source filter intentionally does not copy NixOS test infrastructure into the Rust build source.

`module-eval.nix` additionally rejects shutdown bounds that truncate configured Instance/managed-network drains, checks default and custom-TTL restart delays, and keeps the Instance budget separate from a service memory cap. Fixed UDP remains opt-in: a configured managed port alone opens nothing, zero/absent opt-in ports are refused, and even an explicitly configured TCP API never opens a TCP firewall port. These checks run in `nix flake check`, including the always-running Nix-only CI job. The strict KVM lane remains a separate required native acceptance command, not something rootless container CI can silently skip or claim to have run.
