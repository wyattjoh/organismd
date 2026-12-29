---
status: accepted
---

# Per-App memory limits through cgroups

Open-source workerd enforces no CPU, heap or request-body limit: every isolate gets a null limit enforcer, and nothing in it reports memory pressure or sheds load ([ADR 0023](0023-stock-workerd-in-cluster-mode.md)). celld's `CELLD_MAX_RSS_MB` and its shedding, which [ADR 0002](0002-one-app-one-fleet-one-prefix.md)'s split of the host budget relied on, have no counterpart. So organismd caps each App from outside the process.

## Decision

- **Each Instance runs in its own cgroup v2 sub-cgroup** under organismd's delegated subtree (`Delegate=yes` on `organism.service`), with `memory.max` set to its Ceiling. During a Roll the new Instance gets its own sub-cgroup with the full Ceiling beside the old one, so the budget is briefly exceeded, as before.
- **The Ceiling is a kill line.** The host `budget.memoryMb` and its split stay: an explicit `memoryMb` comes off the budget first, and each App without one gets an even share of the rest. An Instance that passes its Ceiling is OOM-killed by the kernel. organismd treats that as a crash under the normal backoff, reads it from `memory.events` (`oom_kill`), logs it, and reports `oom` as the Instance's last exit.
- **The sub-cgroup is also what stops an Instance.** Once workerd has exited, or at once when it must not drain, organismd writes `cgroup.kill`, which ends every process the Instance started, whatever process group or session it moved to, then waits up to 2 s for them to go and for the Instance's output to close. Under `limits.mode` `none` it kills the Instance's process group instead, which a process can leave, so only `cgroup` guarantees that nothing outlives an Instance.
- **`limits.mode` mirrors `sandbox.mode`.** `cgroup`, the default, refuses to start without a delegated cgroup v2 subtree (macOS included). `none` runs unenforced, warns at startup and says so in status.
- **CPU is not split.** `placementWeight` and `budget.placementWeight` are removed, and the API and the Alchemy provider refuse it. A workerd process runs its Workers on one thread, so an App is already bounded to about one core.
- **The router caps request bodies** at the daemon-wide `limits.maxRequestBodyBytes` (default 1 GiB, celld's), answering 413.
- Status reports each Instance's figures from its cgroup (current and peak memory, OOM kills, CPU), and none under `limits.mode` `none`.

## Considered Options

- **V8 `--max-old-space-size` in `v8Flags`.** Rejected: it is process-wide, caps only the JS heap (not SQLite pages or buffers), and still ends the process when hit.
- **`RLIMIT_AS`.** Rejected: V8 reserves far more address space than it uses, so any useful limit breaks startup.
- **`memory.high` as a soft Ceiling** (throttle and reclaim, close to celld's pressure) with `memory.max` above it. Rejected for now: two numbers to explain for little gain without shedding behind it.
- **One cgroup per App holding both Instances of a Roll.** Rejected: the new Instance could OOM the old one mid-Roll.
- **Best-effort enforcement** with no config key. Rejected: losing `Delegate=` would silently remove every cap.
- **`cpu.weight` or `cpu.max` from `placementWeight`.** Rejected: with one thread per App, CPU fairness adds a knob that rarely matters.

## Consequences

- An App on an automatic share is killed at that share where celld would have shed its coldest cells, so a host whose Apps grow needs explicit `memoryMb` or a larger budget.
- Limits are Linux-only; macOS development and the test harness run `limits.mode` `none`.
- celld's `idleEvictSeconds`, `maxResidentCells` and `ltxRetentionSeconds` have no workerd meaning and are refused.
