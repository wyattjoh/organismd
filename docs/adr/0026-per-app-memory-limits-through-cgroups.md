---
status: accepted
---

# Per-App memory limits through cgroups

_Amended 2026-12-31: a small Ceiling also sets two V8 flags, neither a limit (see [Amendment](#amendment-v8-collects-sooner-under-a-small-ceiling))._

Open-source workerd enforces no CPU or request-body limit, and nothing in it reports memory pressure or sheds load ([ADR 0023](0023-stock-workerd-in-cluster-mode.md)). Since 1.20261229.1 it can limit each isolate's heap, which is off by default and which organismd leaves off. celld's `CELLD_MAX_RSS_MB` and its shedding, which [ADR 0002](0002-one-app-one-fleet-one-prefix.md)'s split of the host budget relied on, have no counterpart. So organismd caps each App from outside the process.

## Decision

- **Each Instance runs in its own cgroup v2 sub-cgroup** under organismd's delegated subtree (`Delegate=yes` on `organism.service`), with `memory.max` set to its Ceiling. During a Roll the new Instance gets its own sub-cgroup with the full Ceiling beside the old one, so the budget is briefly exceeded, as before.
- **The Ceiling is a kill line.** The host `budget.memoryMb` and its split stay: an explicit `memoryMb` comes off the budget first, and each App without one gets an even share of the rest. An Instance that passes its Ceiling is OOM-killed by the kernel. organismd treats that as a crash under the normal backoff, reads it from `memory.events` (`oom_kill`), logs it, and reports `oom` as the Instance's last exit.
- **The sub-cgroup is also what stops an Instance.** Once workerd has exited, or at once when it must not drain, organismd writes `cgroup.kill`, which ends every process the Instance started, whatever process group or session it moved to, then waits up to 2 s for them to go and for the Instance's output to close. Under `limits.mode` `none` it kills the Instance's process group instead, which a process can leave, so only `cgroup` guarantees that nothing outlives an Instance.
- **`limits.mode` mirrors `sandbox.mode`.** `cgroup`, the default, refuses to start without a delegated cgroup v2 subtree (macOS included). `none` runs unenforced, warns at startup and says so in status.
- **CPU is not split.** `placementWeight` and `budget.placementWeight` are removed, and the API and the Alchemy provider refuse it. A workerd process runs its Workers on one thread, so an App is already bounded to about one core.
- **The router caps request bodies** at the daemon-wide `limits.maxRequestBodyBytes` (default 1 GiB, celld's). That is a limit on transfer, never on memory: the router holds no whole body up to it.
  - A declared `Content-Length` over the limit gets 413 before the Worker starts.
  - A body without a declared length is streamed to the Worker as it reads, and counted on the way. At the limit the router aborts the Worker's request, so the Worker's read throws rather than ending as if the body were complete. The client gets 413 if the Worker had not answered yet; otherwise the status is already out, and a response still being sent is cut off. A client that breaks off or misframes such a body aborts the Worker's request the same way (400 if anyone is left to answer).
  - workerd forwards a `GET` or `HEAD` body only untouched, so one without a declared length is still read before dispatch, up to 64 KiB (or the limit, when that is lower), and gets 413 past it. A larger one needs a `Content-Length`.
- Status reports each Instance's figures from its cgroup (current and peak memory, OOM kills, CPU), and none under `limits.mode` `none`.

## Considered Options

- **Read a body without a length to its end before dispatch**, so the Worker never starts on one that is too large. Rejected: the Instance holds the whole body, so one upload under the limit can pass the Ceiling and stop every Worker of the App.
- **Answer 411 to a body without a length.** Rejected: it refuses legitimate streamed uploads.
- **End the streamed body with an error, without aborting the request.** Rejected: workerd passes only bytes and EOF between services, so the Worker would read a cut-off body as a complete one.
- **V8 `--max-old-space-size` in `v8Flags`.** Rejected: it is process-wide, caps only the JS heap (not SQLite pages or buffers), and still ends the process when hit. Measured since: it doesn't keep a busy App under its Ceiling either (see the [Amendment](#amendment-v8-collects-sooner-under-a-small-ceiling)).
- **`RLIMIT_AS`.** Rejected: V8 reserves far more address space than it uses, so any useful limit breaks startup.
- **`memory.high` as a soft Ceiling** (throttle and reclaim, close to celld's pressure) with `memory.max` above it. Rejected for now: two numbers to explain for little gain without shedding behind it.
- **One cgroup per App holding both Instances of a Roll.** Rejected: the new Instance could OOM the old one mid-Roll.
- **Best-effort enforcement** with no config key. Rejected: losing `Delegate=` would silently remove every cap.
- **`cpu.weight` or `cpu.max` from `placementWeight`.** Rejected: with one thread per App, CPU fairness adds a knob that rarely matters.

## Consequences

- An App on an automatic share is killed at that share where celld would have shed its coldest cells, so a host whose Apps grow needs explicit `memoryMb` or a larger budget.
- A Worker may have started, and acted on part of a body without a length, when that body passes the limit. It must treat a failed read as no body, as for any client that disconnects.
- **The failure reaches only the Worker the router calls (its Assets service in between or not).** When that Worker forwards a body without a declared length with `fetch`, to a Durable Object or over a service binding, a cut-off body ends there as if it were complete: workerd carries only bytes and EOF on that hop, even when the Worker passes the request on unchanged. This holds for a body over the limit and for a client that breaks off, and `enable_request_signal` and `request_signal_passthrough` don't change it. The callee can't tell, so a Worker that forwards bodies its callee stores must do one of these: require a `Content-Length` (workerd then fails a short body on every unchanged forward), pass the stream as an RPC argument (which fails when cut), or read the body to its end before it forwards it.
- Limits are Linux-only; macOS development and the test harness run `limits.mode` `none`.
- celld's `idleEvictSeconds`, `maxResidentCells` and `ltxRetentionSeconds` have no workerd meaning and are refused.

## Amendment: V8 collects sooner under a small Ceiling

Amended 2026-12-31. A trivial App with a Ceiling of 256 MB was OOM-killed after about a minute of 500 requests a second, though the same load levels off by itself under a 4 GiB Ceiling. V8 doesn't know the Ceiling: it lets garbage, and the native memory that garbage holds, pile up as if there were room.

**An Instance with a Ceiling below 2048 MB starts with two V8 flags** (`heap_flags` in `src/workerd/config.rs`, through the App Config's `v8Flags`):

- `--max-semi-space-size`: 1 MiB for each 128 MB of Ceiling, rounded down to a power of two and at least 1. V8 then collects the young generation more often.
- `--initial-old-space-size`: four times that. The first full collection then comes earlier.

Neither is a limit, so an App that needs more heap still gets it, up to its Ceiling. The flags follow the Ceiling, so like it they are no part of the App Config's Version. Under `limits.mode` `none` there is no Ceiling to stay under, and none are set.

Measured with workerd 1.20261201.1 and a 256 MB Ceiling on x86-64 Linux, two runs of each case, before and after (1.20261229.1 accepts both flags, but none of this was measured again on it):

| Load | Before | After |
| --- | --- | --- |
| 500 requests a second for up to 240 s, with short, 2 KB and 8 KB URLs and 90 to 238 MiB free at the start | 10 of 10 killed, after 40 to 68 s | 0 of 10 killed |
| As fast as 32 connections allow for 30 s, short and 8 KB URLs | 4 of 4 killed, after 6 s | 0 of 4 killed |

The same steady load with 8 KB URLs under other Ceilings, with nothing held at the start:

| Ceiling | Before | After |
| --- | --- | --- |
| 128 MB | 2 of 2 killed, after 28 s | 0 of 2 killed, peak 81 MiB |
| 512 MB | 0 of 2 killed, peak 416 MiB | 0 of 2 killed, peak 185 MiB |
| 1024 MB (one run each) | not killed, peak 411 MiB | not killed, peak 348 MiB |

The load levels off near 400 MiB without the flags, under 4 GiB too, so Ceilings from 2048 MB up have room for it and get none.

- **Both flags are needed.** With `--max-semi-space-size` alone, the case with 90 MiB free was still killed, after 45 s (2 of 2).
- **An App that needs more heap fares as before.** Holding 100 or 200 MB of objects under 256 MB works with and without the flags, and 300 MB is OOM-killed either way and serves again after about 1.2 s (one run each).
- **A heap limit did not help.** With `--max-old-space-size` at 128 or 64 the App was killed as before, and at 32 or 16 it lasted about 200 s (one run each). A limit of 128 also crashed the App that held 200 MB.
- **The cost is small**, at the flags for 256 MB (four runs each, medians). An App that makes 50 service binding calls a request uses 5% more CPU (2.46 to 2.59 ms) and serves 7% fewer requests flat out (571 to 532 a second). One that computes for 1 ms a request has a p99 of 4.3 instead of 2.6 ms at 400 requests a second. Throughput and CPU of the other cases moved by 3% or less. The second flag makes workerd compile its bootstrap scripts from source, about 2.5 ms of CPU per start.

An App whose live memory passes its Ceiling is still killed.
