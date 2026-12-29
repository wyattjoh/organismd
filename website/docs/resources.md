# Resources

Organism splits one memory budget among your apps and has the kernel enforce each share. It also gives every app a small, fixed set of ports. This page explains both, and what happens when they run out.

## Why Organism does this

On Cloudflare, the platform limits what a worker can use. The open-source workerd has no equivalent: it sets no memory, CPU or request-size limit on the code it runs. Without help, one leaking app could take down every other app on the host.

Organism runs each app as its own workerd process, so it can put a limit around the process.

## The memory budget

`budget.memoryMb` is the memory you are willing to give to apps. It is divided in two steps:

1. Apps with an explicit limit get exactly that amount.
2. The rest is split evenly among the others.

With a budget of 4096 and three apps, one of them set to 1024:

| App | Setting | Limit |
| --- | --- | --- |
| `shop` | `memoryMb: 1024` | 1024 |
| `blog` | automatic | 1536 |
| `wiki` | automatic | 1536 |

Set a limit where you define the worker:

```ts
yield* Cloudflare.Worker("Shop", {
  main: "./shop.ts",
  organism: { memoryMb: 1024 },
});
```

Workers joined by service bindings form one app and share one process, so they share one limit. If two of them set different values, the deploy fails.

You can also change it on the host with `organismctl app update shop --memory-mb 1024`, or go back to a share with `--memory-mb auto`. For an app managed by a stack, change the stack too, or a later deploy may put the old value back.

Organism refuses a change that would push the explicit limits over the budget, or that would leave an automatic app with nothing.

### When limits take effect

An app's limit is fixed when its process starts. Changing an app's own `memoryMb` starts a new process for that app, with no downtime, in the same way as a [deploy](/docs/deploys).

Adding or removing an app changes everyone's automatic share, but Organism does not restart the others to apply it. They keep their old limit until their next deploy or restart. For a while, the limits in force can therefore add up to more than the budget. Give important apps an explicit limit if you want them to be predictable.

### Leave headroom

The budget is not a cap on the whole service. Keep some memory outside it, for two reasons:

- **Deploys overlap.** During a deploy the old and new processes run together, each with the app's full limit. A deploy of a 1 GB app can use an extra 1 GB for a short time.
- **The daemon is not counted.** Neither are `tailscaled`, `pingap` and `cloudflared`.

On an 8 GB host that only runs Organism, a budget of 5 to 6 GB is a sensible start.

## Running out of memory

The limit is a hard stop, not a slowdown. Organism places each process in its own cgroup, sets `memory.max`, and turns swap off for it. An app that goes over its limit is killed by the kernel.

Then:

1. Every worker in that app goes down. Requests in flight fail. Other apps are not affected.
2. The daemon logs `workerd Instance <pid> exited (reason: oom)`.
3. It waits and starts the app again on its last deployed version. The first wait is 1 second, and it doubles up to 60 seconds if the app keeps dying. A process that ran for at least a minute resets the wait.

A killed process cannot hand over its [Durable Objects](/docs/durable-objects). They stay unavailable until its ownership lease runs out, about 20 seconds, even if the new process is up sooner. [Guarantees](/docs/guarantees) covers what happens to recent writes.

Organism does not warn you as an app approaches its limit, and workerd does not shed load. Watch `MEMORY` against `CEILING` in `organismctl status`; see [observability](/docs/observability).

The limit covers the whole process: JavaScript heaps, SQLite caches, buffers and the runtime itself.

### Turning limits off

`"limits": { "mode": "none" }` runs apps with no memory limit. It is the only choice on macOS and the simplest when you start the daemon from a shell. The daemon logs a warning, and status shows no memory or CPU figures, because those come from the cgroup.

## CPU

Organism does not limit CPU. One workerd process runs its workers' JavaScript on a single thread, so a busy app is held to roughly one core. It also means the workers in an app share that thread, and one stuck in a long computation delays the others. Split heavy work into its own app.

There is no per-request CPU limit like Cloudflare's. A worker in an endless loop keeps going until you deploy a fix or delete the app.

## Request size

`limits.maxRequestBodyBytes` caps request bodies for all apps, at 1 GiB by default. Larger requests get a `413`. When a request does not declare its length, Organism has to read the body to the end before your worker sees it, so a worker cannot stream such an upload as it arrives.

## Ports

Each app gets a block of four loopback ports from `portRange`, 20000 to 29999 by default. That is room for 2,500 apps.

| Port in block | Use |
| --- | --- |
| 1 | HTTP, first slot |
| 2 | Internal cluster traffic, first slot |
| 3 | HTTP, second slot |
| 4 | Internal cluster traffic, second slot |

A deploy starts the new process in the free slot and then switches traffic, so an app alternates between two HTTP ports. A crash or a daemon restart keeps the current one, unless something else has taken it, in which case the app moves to another block.

Tailscale and public hostnames follow the port for you. If you run your own proxy, read the current port after each deploy:

```sh
organismctl app show shop --json | jq .port
```

Two rules apply when you choose a range:

- **Stay below the kernel's ephemeral ports**, 32768 to 60999 on most Linux systems. With the sandbox on, the daemon refuses an overlapping range.
- **Keep it clear of ports your workers need to reach.** The sandbox stops workers from connecting to any port in the range, on any host. If a worker must call a service on port 25000, choose a range without it.

If no block is free, creating an app fails with an error that names the range.
