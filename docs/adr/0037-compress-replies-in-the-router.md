---
status: accepted
---

# Compress replies in the App router

The generated router ([ADR 0029](0029-generated-router-service.md)) compresses every reply worth compressing, on its way out. There is no setting: a Worker opts one reply out with `Cache-Control: no-transform`, or sets its own `Content-Encoding`. It uses Brotli at quality 4 or gzip, whichever the client's `Accept-Encoding` ranks higher, and Brotli on a tie. The exact rules are in the [feature reference](../../skills/organismd/references/features.md#reply-compression).

The router is the one place every request passes, however it came in. Tailscale Serve covers only tailnet and Funnel traffic and Pingap only public hostnames, and an operator's own ingress has neither; organismd stays out of the request path ([ADR 0010](0010-services-proxy-to-one-node.md)).

zstd is not offered. Browsers that take it also take Brotli, so it would add an encoder and a ranking rule to shrink replies already covered.

## Mechanism

The first design set `Content-Encoding` on the reply and let workerd encode the body. workerd's encoder holds output back until it has enough of it, except for `text/event-stream`, so a streamed reply's first chunk did not reach the client while the Worker was still writing. The router therefore runs `node:zlib` itself, flushes after every read and passes the result through with `encodeBody: "manual"`. It reads at most one read ahead of the client, and a failed read errors the reply before the encoding is ended, so a cut-off reply never looks complete.

## Cost

Measured on a developer machine over loopback, with the pinned workerd and JSON bodies. Read them as magnitudes, not as what a host will do.

| Reply | Plain bytes | Brotli bytes | CPU added per request |
|---|---:|---:|---:|
| 5 KB | 5,120 | 1,305 | about 0.25 ms |
| 220 KB | 225,280 | 45,978 | about 2 ms |
| 1.4 MB | 1,433,600 | 289,325 | about 7.5 ms |
| 200 chunks of 100 B, back to back | 20,000 | 9,046 | about 6 ms |

Many small chunks are the worst case: flushing each one costs bytes and CPU that compressing the whole reply at once would not (workerd's encoder sent about 4,000 bytes for the last row, by holding it back).

Every reply in flight holds an encoder in the App's Instance, inside its memory Ceiling ([ADR 0026](0026-per-app-memory-limits-through-cgroups.md)). A Brotli reply that has just started took about 0.6 MB and a gzip one 0.3 MB; a stream of several MB took about 2 to 2.5 MB with Brotli and 1 MB with gzip. Brotli's window is 512 KiB for this reason: the default 4 MiB window took about 5 MB for the same long stream, and on the measured bodies the replies were no smaller.

The router releases an encoder when its reply finishes, fails or is cancelled, by calling `reset()` and then `destroy()`, and an encoder that errors is destroyed with its stream. `reset()` is there because `destroy()` alone did not free the memory at once: over 20 rounds of 200 concurrent 512 KB Brotli replies, three runs each on macOS, the mean physical footprint across the rounds was:

| Replies | `destroy()` only | `reset()` first |
|---|---:|---:|
| finished | 445 to 838 MB | 279 to 377 MB |
| failed | 733 to 817 MB | 342 to 517 MB |
| cancelled | 555 to 592 MB | 454 to 769 MB |

Cancelled replies show no clear difference. The footprint rose and fell from round to round. Resident size is not returned when replies end, plain ones included: with `reset()` it ended 0.9 to 1.5 GB above idle after round 20, rising quickly at first and in some runs still creeping up, so these runs don't show where it stops. A client that leaves a reply that has gone quiet is not noticed until the Worker writes again, with or without compression.

## Consequences

- A strong `ETag` on an encoded reply is sent weak, since the bytes are no longer the ones it names. A client that sends it back in `If-Match` fails the strong comparison that header requires, and a Worker that compares `If-None-Match` as a plain string no longer matches.
- A reply without a `Content-Length` is compressed whatever its size, an empty one included: knowing better would mean holding its headers until the first chunk.
- Compressing a reply that holds a secret next to text an attacker chooses can leak the secret through the reply's length (BREACH). The risk is accepted, as Cloudflare and most web servers accept it; `Cache-Control: no-transform` is the way out.
