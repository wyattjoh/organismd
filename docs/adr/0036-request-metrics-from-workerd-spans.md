---
status: accepted
---

# Count each App's requests from workerd's spans, in organismd

organismd knows whether an App runs and how much memory it takes, not how many requests it answered, how many failed or how long they took. Recording is on by default, with an off switch for each App.

## Decision

- **Capture through workerd's OTLP export.** The App Config turns tracing on and exports over HTTP to a Unix socket organismd serves, one for each Instance, in a private directory outside `dataDir`. The socket says which App and Version a batch is from; the spans are not trusted to name either. Under Landlock the Instance gets `LANDLOCK_ACCESS_FS_RESOLVE_UNIX` on that directory alone. A grant on the socket file stops working once the socket is recreated, and a missing grant fails without a word.
- **Out of the request path.** workerd sends batches on its own, so a slow or absent receiver fails no request. The receiver still must never stall, since a stuck one costs the App the most memory: it reads a batch, answers, and decodes afterwards, and refuses what it can't take.
- **A batch delay of 100 ms**, which in the memory measurements cost far less than 1 s and still exported every request at a steady rate.
- **Counting is organismd's.** A cell for each App, Worker, Version and minute holds the count, the count by trigger and by status class, the errors, and a histogram of durations. Only a Worker's invocation spans are counted. No URL, header, message or stack trace is copied or kept.
- **Histograms, not percentiles.** Bucket `i` holds the durations in (2^(i/8), 2^((i+1)/8)] microseconds, sparse, so two histograms merge exactly by adding and any percentile of any range is within about 4.5%. Percentiles of minutes can't be combined into those of an hour.
- **Bounds.** An Instance is untrusted. Batches are capped in size, connections and number waiting, and decodes in number. At most 8 Versions of an App are counted apart in an hour, the rest as `other`. All Apps together have 64 MiB of metrics memory, by an estimate of about 100 bytes a cell and 6 a histogram bucket, so about 160 to 340 bytes a cell; past it no cell is made or grown, and what would have been counted is counted as dropped. Only a minute holding drops is still made, at most 1,440 for each App. Minutes older than 24 hours go.
- **Small cells.** A minute's cell names its Worker and Version by ids into a table each App keeps them once in, freed as the minutes naming them go; an App has at most 65,536 names at once, and a cell needing one more is refused and counted as dropped. Counters are 32 bits and stop at their largest.
- **Reads are bounded too.** A read copies at most an hour of minutes under one hold of the lock, and answers nothing for an incarnation deleted meanwhile. Two reads are answered at once, one for each caller (an API token, or the Unix socket's callers together), and made off the async threads; a read waits 10 s for its place, then is refused with 503 and `Retry-After`. A place is held until its body is sent or dropped, and a body has 30 s: past that it is dropped and the answer ends short of its `Content-Length`.
- **Figures belong to an incarnation.** Deleting an App removes them, and an App created again under its name starts from nothing.
- **CPU and memory per Instance.** The sampler that already reads each Instance's cgroup CPU time every 5 s reads its memory in the same step, and the two are kept by the minute as a sum, a number of samples and a maximum, so hours merge exactly. An Instance is named by its generation, and a restart under it goes on in the same series unless its Version or Ceiling changed; the two Instances of a Roll are never added together. At most 16 Instances of an App are kept in an hour, a further one not at all, within the same 64 MiB (about 70 bytes a minute of one Instance). It doesn't depend on request recording. Without a cgroup there is no entry, rather than zeros.
- **In memory for now.** `GET /apps/{name}/metrics` serves the last 24 hours, and a restart of organismd loses them.

## The off switch

The App setting `recordRequests` (default true) is taken by a create, a PATCH, a Commit's settings, `organismctl app update --record-requests` and the provider's `organism` key. Off leaves the socket out, and with it the tracing, the router's `test` entrypoint and the receiver, rather than sampling nothing, so an App pays nothing for it. A change Rolls the App and leaves its App Config Version alone. The metrics route says `recording: false` and still answers what was counted before. The Registry record holds the field only when it is false, so an older organismd still reads every other App; it skips the record of one that turned recording off, which is why recording is turned back on before a rollback.

## Storage

A later change adds it.

- Outside the App's Prefix, which the App's own credentials can write, through the fenced Bucket.
- **Two rings of fixed keys for each App**: 25 hourly objects of minute cells (hour modulo 25) and 31 daily objects of hourly cells (day modulo 31), so an App never holds more than 56.
- Each object states its own hour or day, its format version, the histogram scale and the App's incarnation, and a reader ignores one that doesn't match.
- Changed objects are saved every 5 minutes, different Apps' spread over that time, and on a clean stop. The last 24 hours are loaded at start; longer ranges are read from the bucket when asked for.
- Overwriting is the cleanup, and deleting the App deletes both rings. No bucket lifecycle rules, which not every store enforces.

## Cost

Measured with recording on at a batch delay of 1 s, on Linux in the sandbox with a receiver that only counted spans. CPU and latency at the 100 ms delay were not measured.

| Measure | Added by recording |
| --- | --- |
| CPU per request, small request | about 0.06 ms |
| CPU per binding call | about 0.025 ms |
| Median latency, steady load | none measurable; 1.4 ms with 50 binding calls a request |
| Throughput, flat out | 5 to 36% less |
| Memory after 20 s of steady load | 9 to 32 MiB |

**Counts are exact only below saturation.** workerd's export queue has a fixed size, and it drops spans when the queue is full. Flat out, as few as 12% of the spans of requests with large URLs or many binding calls arrived. organismd can't count what never arrived; it can only say that workerd reported dropping.

## Considered Options

- **A counting proxy in front of each Instance.** Rejected: it would sit in the request path, and sees only what enters over HTTP.
- **Tail Workers.** Rejected: about four times the CPU of the spans, and one POST for every request.
- **SQLite on the host.** Rejected: it stays behind when organismd moves to another host, while its other state is in the bucket.
- **Storing percentiles.** Rejected: they can't be merged, as above.

## Consequences

- The memory limit is shared, not split: one App with many Workers and widely varied durations can fill it, and then other Apps' new figures are refused and show as drops.
- An App near one core, or one making many binding calls for each request, loses noticeable throughput and may want recording off.
- The last batch of a stopping or killed Instance, at most one delay's worth, can be lost.
