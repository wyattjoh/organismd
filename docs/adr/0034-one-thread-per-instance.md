---
status: accepted
---

# Run each Instance on one thread

From 1.20261229.1 workerd in cluster mode serves an App on several threads by default: one for each CPU, or for each 256 MiB of its memory limit if that is fewer. Each thread has its own copy of every Worker.

## Decision

organismd starts every Instance with `--multithreaded=off`, as all releases before it ran.

- **An App reads its own KV writes.** workerd's KV Worker caches what it reads for 60 s in a global variable, one per thread, and a write updates only the copy of its own thread. With threads, 195 of 200 reads right after a write returned the old value; on one thread none did (2 runs each).
- **A Worker's global variables stay shared by all of its requests.** With threads, a request can land in another copy and find them empty. Cloudflare promises no such sharing either, but Apps here have always had it, and three of organismd's own tests failed without it.
- **Memory stays small.** On a host with 30 CPUs and no memory limit, one plain App held 1,000 to 1,600 MB after some requests, against about 120 MB on one thread. With a limit of 512 MB, an App under load (64 connections, Durable Objects and D1) ran out of memory and was restarted in 3 of 3 runs; on one thread it stayed below its Ceiling in 3 of 3.
- **A hung App is still found.** ADR 0030 takes an App that fails every readiness probe for hung, because its one thread is blocked. With several, the probe goes on answering while requests on the blocked thread hang, until workerd's own watchdog ends the process after 60 s, whatever `unreadyRestartSeconds` says.

## Consequences

- **Threads would be faster.** At a limit of 4 GiB (16 threads) a plain Worker answered about 165,000 requests a second against 18,000 on one thread, and Durable Object writes ran at about 6,300 against 2,300, in two runs each. Threads could become a setting for an App that needs that; it would have to answer the points above.
- Correctness doesn't decide it: with and without threads, no increment or D1 write was lost, batches stayed whole and each alarm fired once (3 runs each). Calls sent without waiting reach a running object in order. They reach one that is still starting out of order, with threads or without.
- Releases that read layout 1 don't know the flag. Only tests run one, without it.
