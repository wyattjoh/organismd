---
status: accepted
---

# Restart an Instance that stops answering

Open-source workerd enforces no CPU limit ([ADR 0023](0023-stock-workerd-in-cluster-mode.md), [ADR 0026](0026-per-app-memory-limits-through-cgroups.md)), and an Instance runs its Workers on one thread. A request that never yields, such as an endless loop in code a Worker evaluates, holds that thread for good: every other request to the App, and its `GET /ready`, waits behind it. organismd only reported such an Instance as `not ready`, so the App stayed down until someone stepped in. On 2026-12-30 that took 12 minutes, and the deploy meant to fix it failed because the hung Instance could not hand off before its D1 migrations.

## Decision

- **A published Instance that fails every readiness probe for `unreadyRestartSeconds`** (top-level config, default 30, greater than 0) is hung. organismd SIGKILLs it without SIGTERM, since a blocked thread can't drain, logs it, reports `unready` as its `exitReason`, and restarts it like a crash: under the normal backoff, and counted in `restarts`.
- **Only a published Instance counts.** One that is starting, a Roll's candidate and a candidate running D1 migrations are not published yet; they have `rollTimeoutSeconds` and `d1.migrationTimeoutSeconds`.
- The probe is the one status already runs every second; nothing new reaches the Instance.
- **A predecessor that died without handing off no longer fails a Commit with D1 migrations.** Once organismd has reaped it, the migrations wait until the ownership leases it held lapse (24 s from its death: workerd's 20 s lease and the 4 s of clock skew it allows for), then run. The wait also covers an Instance that died shortly before the deploy, even if its replacement already runs. If organismd can't confirm that the process is gone, no migration runs, and the error says so and to deploy again.
- **One App is restarted by hand by changing its memory limit** (`organismctl app update --memory-mb`), which Rolls it on the same Version. There is no separate restart command.

### Why migrating after a kill is safe

This replaces the earlier rule that only a clean exit authorizes the migrations. That rule never protected acknowledged data:

- workerd acknowledges a Durable Object write, D1's included, only once the bucket holds it and the object's owner record still names the writer, so a killed Instance loses only writes nobody was told had succeeded.
- The next owner claims the object at a new ownership epoch, after the dead one's lease lapsed. A write the dead Instance had in flight lands under the old epoch, where nothing reads it.
- It is what already happened when an Instance crashed just before a deploy.

The migrations wait because a request for the database fails (`Network connection lost`) while the dead owner's lease holds.

## Considered Options

- **Limit CPU time in workerd.** Not possible with the pinned release (1.20261201.1). Its `LimitEnforcer` interface has the hooks, but the server always installs `NullLimitEnforcer` and `NullIsolateLimitEnforcer` (`src/workerd/server/factory/worker-factory.c++`), whose `enterJs` does nothing, and its Config has no field for a limit. Worker Loader accepts `limits: { cpuMs, subRequests }` for a loaded Worker or an entrypoint, but nothing in the open-source server enforces them, so setting `cpuMs` does not stop a loop. Enforcing it means maintaining a fork of the runtime.
- **`cpu.max` on the Instance's cgroup.** Rejected: it slows a hung thread but never frees it.
- **Report only.** Rejected: one bad request takes the App down indefinitely.
- **Go on refusing the deploy, with a clearer message.** Rejected: the data is safe, and the deploy is often the fix for the loop.

## Consequences

- An App is down for at most about `unreadyRestartSeconds` plus the crash backoff per hang, and the requests in flight when it is killed fail. Its Durable Objects, KV and D1 become available to the replacement once the killed Instance's ownership lease expires, up to about 20 s later.
- A request that hangs every time it runs restarts the App each time; the backoff grows while restarts come within a minute of each other.
- An Instance that is merely busy for longer than `unreadyRestartSeconds` is killed too, a long synchronous computation or D1 query included; raise the setting for such Apps. It applies to the whole Organism.
- Raising it helps only up to about 60 s. Since workerd 1.20261121.1 an Instance keeps its cluster lease on a thread of its own, and that thread ends the process once the event loop has made no progress for 60 s (`stall_ms` in `src/workerd/server/cluster/logic/lease.rs`), so that peers can take over its objects. That limit is fixed in workerd. With a higher setting organismd sees a crash instead of `unready` and restarts the Instance under the same backoff.
- A deploy with D1 migrations onto a hung App takes about 35 s longer: 10 s for the drain that never comes, then the leases.
