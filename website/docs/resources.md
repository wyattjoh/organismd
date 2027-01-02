# Resources

## The memory budget

`budget.memoryMb` is the memory you give to apps. Apps with an explicit limit get exactly that amount, and the others split the rest evenly. With a budget of 4096:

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

Workers in one [app](/docs/architecture) share one limit. If two of them set different values, the deploy fails.

On the host, use `organismctl app update shop --memory-mb 1024`, or `--memory-mb auto` to return to a share. If a stack manages the app, change the stack too, or a later deploy may put the old value back.

<!-- agents -->
Organism refuses a change that would push the explicit limits over the budget or leave an automatic app with nothing.
<!-- /agents -->

### When limits take effect

Changing an app's limit starts a new process and switches to it without downtime.

Adding or removing an app changes the automatic shares, but the other apps keep their old limit until their next deploy or restart. Until then, the limits can add up to more than the budget. Give important apps an explicit limit.

### Leave headroom

Keep some memory outside the budget. During a deploy the old and new processes each have the app's full limit, so a 1 GB app can use an extra 1 GB for a short time. The daemon, `tailscaled`, `pingap` and `cloudflared` are not counted either.

On an 8 GB host that only runs Organism, start with a budget of 5 to 6 GB.

## Running out of memory

The limit covers the whole process, and swap is off. When an app goes over it:

- The kernel kills the app, and requests in flight fail. Other apps are not affected.
<!-- agents -->
- The daemon logs `workerd Instance <pid> exited (reason: oom)`.
<!-- /agents -->
- The daemon starts the app again after 1 second. The wait doubles up to 60 seconds if the app keeps dying.

[Durable Objects](/docs/durable-objects) can stay unavailable for about 20 seconds after the kill. [Guarantees](/docs/guarantees) covers recent writes.

<!-- agents -->
Under a limit below 2048 MB, V8 is started with a smaller young generation (`--max-semi-space-size`, `--initial-old-space-size`), so garbage from steady traffic is collected before it fills the limit. The flags don't cap the heap: an app is killed only when its process passes the limit.

<!-- /agents -->
There is no warning as an app approaches its limit. Watch `MEMORY` against `CEILING` in [`organismctl status`](/docs/observability).

### Memory for an import

[Importing Durable Objects](/docs/cli#import) runs under the app's limit, and needs at least 256 MB. Large rows and key-value values need more. If the limit is too low, the import is refused before the app stops, and the message names the limit to set.

For an object of several hundred MB, give the app 2 GB or more for the copy, export or import: the figure the command asks for is too low there, and nothing checks for it.

<!-- agents -->
The need is 160 MB and 19 MB for each MiB of the largest row or value, at least 256 MB. So a value of 32 MiB needs 768 MB. To that come 72 MB for each MiB of the largest schema and 1 MB for every 16 of its tables, indexes, views and triggers. An object with an FTS5 table of external content needs 160 MB and 33 MB for each MiB of its rows, and can't be imported with more than 64 MiB of them. With limits off, only the 64 MiB hold.

In a rehearsal with rows of 1 MiB, the copier used 1.0 to 1.4 GB; at 1024 MB the export of a 755 MB object was killed, and the import needed a second copier. The cause isn't known.
<!-- /agents -->

### Turning limits off

`"limits": { "mode": "none" }` runs apps with no memory limit. It is required on macOS. Status then shows no memory or CPU figures.

## CPU

An app runs its JavaScript on one thread, so a busy app uses roughly one core. A long computation in one worker delays the others in the same app, so put heavy work in its own app.

There is no per-request CPU limit. An app that stops answering, for example because of an endless loop, is killed and restarted after `unreadyRestartSeconds`, 30 by default. If your app does long computations or queries, raise [the setting](/docs/configuration#resources).

<!-- agents -->
There is no per-request CPU limit, and the `cpuMs` limit of a dynamically loaded worker has no effect. A worker in an endless loop blocks the whole app, so the daemon restarts an app that stops answering:

1. The daemon checks every app once a second. If a serving app fails every check for `unreadyRestartSeconds`, 30 by default, the daemon kills it. Requests in flight fail.
2. It logs `workerd Instance <pid> failed its readiness probe for 30s; killing it`.
3. It starts the app again after 1 second, or later if the app keeps hanging, as after running out of memory.

An app that is starting, being deployed or running D1 migrations is not affected. An app that is only busy, with a long computation or D1 query, looks the same as one that hangs. If yours can block for that long, raise [`unreadyRestartSeconds`](/docs/configuration#resources), which applies to every app. Values above 60 have no further effect on a blocked app: workerd ends itself after about 60 seconds without progress.
<!-- /agents -->

## Request size

`limits.maxRequestBodyBytes` caps request bodies for all apps, at 1 GiB by default. A request that declares a larger `Content-Length` gets a `413` before your worker runs.

If a request does not declare its length, your worker receives the body as it arrives. At the limit the body is cut off, and your worker's read of it fails.<!-- agents --> That failure is lost if your worker passes the body on with `fetch(request)`, to a Durable Object or another worker: the receiver sees a cut-off body as a complete one, whether it went over the limit or its client left. Where that matters, require a `Content-Length`, pass the stream over RPC, or read the body before you forward it.<!-- /agents -->

<!-- agents -->
A `GET` or `HEAD` body that does not declare its length may hold at most 64 KiB.
<!-- /agents -->

## Ports

Each app gets four loopback ports from `portRange`, 20000 to 29999 by default. That is room for 2,500 apps. With `tailscale.appMachines` on, an app takes four more for every two workers with a service.<!-- agents --> If no block is free, creating an app fails with an error that names the range.<!-- /agents -->

An app's HTTP port changes with each deploy. Tailscale and public hostnames follow it. If you run your own proxy, read the port after each deploy:

```sh
organismctl app show shop --json | jq .port
```

When you choose a range:

- **Stay below the kernel's ephemeral ports**, 32768 to 60999 on most Linux systems. With the sandbox on, the daemon refuses an overlapping range.
- **Leave out ports your workers need to reach.** The sandbox stops workers from connecting to any port in the range, on any host.
