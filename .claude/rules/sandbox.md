---
paths:
  - "src/sandbox.rs"
  - "src/sandbox/**"
  - "src/process.rs"
  - "src/daemon.rs"
  - "src/supervisor.rs"
  - "src/supervisor/change.rs"
  - "src/config.rs"
  - "tests/sandbox.rs"
  - "tests/harness/mod.rs"
  - "tests/harness/daemon.rs"
---

# Sandbox

Keep every Node in its own Landlock domain whenever `sandbox.mode` is `landlock`, the default. A Node keeps organismd's uid, so its domain is all that stands between a compromised Worker and organismd's credentials, other Apps' data and Nodes, and the TCP API. Read ADR 0011 (`docs/adr/0011-landlock-node-sandbox-and-public-endpoint.md`) before changing what a Node may reach.

`src/sandbox.rs` plans and builds the rulesets; `src/sandbox/landlock.rs` is the only module that makes Landlock syscalls (raw `libc::syscall` 444-446, no crate, following the UAPI header of Linux 7.2/ABI 10 but using only what ABI 9 offers; every call is `Unsupported` off Linux). Keep the planning pure (`connect_ports`, `node_ports`, `path_plan`, `resolve`, `check_data_dir`) and unit-tested, and the syscalls in `Sandbox::prepare`, `BaseRuleset::{for_node, for_workerd}` and `sandbox::confinement`.

- **Never unconfined.** While the sandbox is on, a Node starts confined or not at all: `Supervisor::spawn_node` takes a `BaseRuleset` and bails (`the sandbox has no ruleset for the Node`) without one, and any error in building or enforcing the ruleset fails the start. `sandbox.mode` `none` is the only way to run Nodes unconfined; organismd then logs a warning, and `organismctl status` prints `Sandbox: none (warning: …)`.
- **Startup refusals** happen in `daemon::run` before the Bucket lease (see [Daemon](daemon.md) for the whole order): `workerd::locate` resolves workerd to its realpath once, and that path is both confined and run; under `landlock`, `check_sandbox` refuses no Landlock ABI 9 (`sandbox::check_abi`, with distinct messages for non-Linux, ENOSYS and EOPNOTSUPP, each pointing at `sandbox.mode` `none`), a `portRange` overlapping `net.ipv4.ip_local_port_range` (`check_ephemeral`), a grant that holds `dataDir` or lies in it (`check_data_dir`), and a grant that holds one of organismd's credentials: the secrets identity, the tunnel token or the API socket (`Sandbox::check_private`; not the config, which holds no credential and on NixOS sits in the store every Node reads).
- **Bound ports.** `daemon::serve` builds the `Sandbox` again with the TCP API port as bound (a kernel-picked port is denied too) and hands it to `Supervisor::with_sandbox` with the `SandboxView` (`mode`, `abi`) status reports. For native Apps derive the private binding from the same bound socket address, never from the configured port or a wildcard.
- **One ruleset per Node.** Rules only accumulate, so a ruleset never serves two Nodes: `Sandbox::prepare` builds a fresh `BaseRuleset` for each start (resolving symlinks anew, so a moved resolver config is followed), and `BaseRuleset::for_node` consumes it. Building takes tens of thousands of syscalls (about 25 ms, on `spawn_blocking`), so every spawn path (create, restore, `retry_start`, a supervised restart, a Roll, the release of a Commit's held starts) calls `Supervisor::node_base` (which also ensures the App's storage credentials, see [Storage credentials](storage.md)) before it takes the `apps` lock and passes the result into `spawn_node`.
- **Grants.** `HANDLED` handles every filesystem right, TCP bind and connect, and the signal and abstract-UNIX-socket scopes; everything else under `dataDir` is denied by omission. Every Node may connect to every TCP port except `portRange` and the TCP API's (the API port must lie outside the Node range; a loopback bucket endpoint's port is allowed even inside them), read and execute workerd and `LIBRARIES`, read `ETC_READ`, the TLS paths `SSL_CERT_FILE`/`SSL_CERT_DIR`/`NIX_SSL_CERT_FILE` name, `HOST_READ` (a few `/proc`, `/sys` and `/dev` entries), and `sandbox.readPaths`, read and write `/dev/null`, and resolve the nscd and systemd-resolved sockets. `for_node` adds the Node's data directory (`NODE_DIR`: everything but execute, device creation and device ioctls; it creates the directory and its `tmp/`), bind on its own slot's two ports and connect only on the other slot's peer cluster port, where workerd peers with a Roll's other Node, so a Worker can't reach its own Node's unauthenticated operator routes nor either public port (`node_ports` refuses a port that isn't a slot's public port; ADR 0011's amendment records the Roll-window residual), and connect to the TCP API only when `sandbox.apiApps` names the App. A grant on a file keeps only `FILE_ACCESS`; a missing path is skipped. Add a host path to `HOST_READ` or `ETC_READ` only for what workerd itself needs on every host; leave host-specific needs to `sandbox.readPaths`.
- **App Worker outbound.** The generated App Config gives every App Worker the explicit network service `__organism-network` (`allow = ["public", "private", "local"]`) as its `globalOutbound`, instead of workerd's public-only default, so Workers reach loopback, LAN and tailnet hosts as they did under celld. workerd's filter (kj `NetworkFilter`) takes "private" as 10/8, 100.64/10 (so Tailscale's CGNAT range), 169.254/16, 172.16/12, 192.168/16, fc00::/7 (IPv6 ULA, so Tailscale's fd7a:115c:a1e0::/48) and fe80::/10, plus everything "local" is (127/8, ::1, 0.0.0.0, ::); "local" alone would not cover the tailnet. Landlock, not this filter, keeps a Worker off other Apps' ports, its own Node's ports and the API. Built-in Workers keep their own outbound: the R2 proxy's is the store-only ExternalServer, the router, Operator, KV and D1 Workers make no global fetch. Changing the list changes every App Config Version.
- **workerd candidates.** Use `base.for_workerd(&program, &node_dir, cluster.port(), api_app)` with the resolved executable given to the launcher. Grant execute without overlapping `dataDir`, bind only the second (cluster) port of the selected slot, and connect only to the other slot's cluster port within the Node range. Pass the App name as `api_app` only if its Config has the private API binding; reuse `allow_api_port` with the existing `sandbox.apiApps` match. Landlock restricts the port; the private workerd service pins both address and port. organismd binds the public and private Unix Operator listeners and passes the descriptors; the child does not bind those paths. A sandbox error refuses the candidate, not its confinement.
- **`pre_exec` order** (`process::supervise`, which also puts the child in its own process group): `PR_SET_PDEATHSIG` SIGKILL, then the `getppid` check, then `sandbox::confinement`: add `/proc/self` (read, so workerd finds its cgroup limits), set `PR_SET_NO_NEW_PRIVS`, and `landlock_restrict_self` with `RESTRICT_SELF_LOG_NEW_EXEC_ON`, so denials after the exec reach the kernel's audit log. The closures make only syscalls and allocate nothing. Keep the parent-death signal first, so a Node organismd lost dies however it was confined. The ruleset's descriptor is close-on-exec and dropped after spawn.
- **Who is confined.** Only Nodes take a ruleset; operator commands run unconfined, from the cleared environment every child process gets ([Secrets](secrets.md)). Every Node, confined or not, gets `HOME` and its working directory set to its data directory and `TMPDIR` to its `tmp/`.
- **`sandbox.apiApps`** lives in the daemon config only, so no App grants itself the API; the console's App is the expected entry, since its Worker reads `/events` (see [Console](console.md)).
- **Status.** `GET /status` reports `sandbox: {mode, abi}` and each Node `sandboxed`; organismd logs the mode and ABI as it starts.

## Tests

`tests/sandbox.rs` runs a probe Worker that fetches a URL it is given and reports what happened: it reaches a harness listener outside `portRange`, but neither its own Node's public or operator port, another App's, nor the TCP API; Nodes report `sandboxed` and run with `NoNewPrivs: 1` (`process_no_new_privs`); an App `sandbox.apiApps` names reaches the API while others don't; and a sandboxed App Rolls and crash-restarts with its Durable Object state. Each test first calls `sandbox_available`, which prints `SKIPPED <test>: …` and passes on a kernel without Landlock ABI 9 (`harness::landlock_abi`), unless `ORGANISM_REQUIRE_SANDBOX` is exactly `1`, which turns that skip into a failure. Every other test runs under `harness::sandbox_mode()` (see [Integration Tests](integration-tests.md)), so on a Landlock host the whole suite is sandboxed. Pass `DaemonConfig::sandbox`, `sandbox_read_paths` and `sandbox_api_apps` for the config section:

```rust
let daemon = harness.daemon_with(&bucket, DaemonConfig {
    sandbox: Some("landlock".into()),
    sandbox_api_apps: vec!["console".into()],
    ..DaemonConfig::default()
});
```

To read a denial on a Linux host, run `journalctl -k` (or the audit log) right after it: `RESTRICT_SELF_LOG_NEW_EXEC_ON` logs each denied access with the path or port.
