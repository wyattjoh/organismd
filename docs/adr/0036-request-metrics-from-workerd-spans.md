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
- **Figures belong to an incarnation.** Deleting an App removes them, in memory and in the bucket, and an App created again under its name starts from nothing.
- **CPU and memory per Instance.** The sampler that already reads each Instance's cgroup CPU time every 5 s reads its memory in the same step, and the two are kept by the minute as a sum, a number of samples and a maximum, so hours merge exactly. An Instance is named by its generation, and a restart under it goes on in the same series unless its Version or Ceiling changed; the two Instances of a Roll are never added together. At most 16 Instances of an App are kept in an hour, a further one not at all, within the same 64 MiB (about 40 bytes a minute of one Instance). It doesn't depend on request recording. Without a cgroup there is no entry, rather than zeros.
- **Kept in the bucket.** `GET /apps/{name}/metrics` serves 24 hours of minutes from memory, and 7 or 30 days of hours from the bucket (see [Storage](#storage)).

## The off switch

The App setting `recordRequests` (default true) is taken by a create, a PATCH, a Commit's settings, `organismctl app update --record-requests` and the provider's `organism` key. Off leaves the socket out, and with it the tracing, the router's `test` entrypoint and the receiver, rather than sampling nothing, so an App pays nothing for it. A change Rolls the App and leaves its App Config Version alone. The metrics route says `recording: false` and still answers what was counted before. The Registry record holds the field only when it is false, so an older organismd still reads every other App; it skips the record of one that turned recording off, which is why recording is turned back on before a rollback.

## Storage

- **Outside the App's Prefix**, which the App's own credentials can write: `_organism/metrics/<app>/`, written through the fenced Bucket, so nothing is written after the lease is lost.
- **Two rings of fixed keys for each App**: 25 hourly objects of minute cells (`hour-00` to `hour-24`, the hour since the Unix epoch modulo 25) and 31 daily objects of hourly cells (`day-00` to `day-30`), so an App never holds more than 56. Overwriting is the cleanup. No bucket lifecycle rules, which not every store enforces.
- **An object** is four magic bytes, a format byte and zlib-compressed JSON that names its own hour or day, the histogram scale and the App's incarnation, and each Worker and Version once. A minute or hour holds its cells, its drops and each Instance's CPU and memory as sums, numbers of samples and maxima. A reader ignores one that doesn't match or doesn't decode, and it is overwritten only when its slot's turn comes. One of a newer format is never overwritten: organismd stops saving that App and logs it once. At most 4 MiB is read, inflating to at most 16 MiB and 65,536 cells and Instance entries.
- **One writer for all Apps.** What changed is saved about every 5 minutes, different Apps at different times in that interval, at most 4 at once. An hour is copied under the metrics lock and encoded and written outside it. Nothing is copied before it is about to be written, so a slow or failing bucket queues nothing: the hour stays marked, is retried with backoff and is written as it then is. A clean stop saves what changed within 5 s for all Apps.
- **Days are built from complete hours.** Five minutes after an hour ends, its minutes are added up and written into its day, replacing what the day held of that hour, so doing it again changes nothing. A day object is read before it is written.
- **Loading before writing.** At start the 25 hourly slots are loaded into memory in the background, newest first, while Apps serve and count. An hour is written whole, so no App's hours are written until they are loaded, and each is merged once: a restart neither loses nor doubles what was saved. Complete hours found there are rolled into their days, so an hour that the last run stored but did not roll up is not lost, however long organismd was down. An hour that memory holds only in part (older than 24 hours, or refused by the memory limit) is not written again.
- **Longer ranges** are read from the daily objects when asked, at most 31, under the same two places as other reads. For the last 24 hours, whichever of the stored day and memory counted more of an hour is answered.
- **Deleting the App** deletes its Prefix under `_organism/metrics/` in the same retried cleanup as its deploy history, after any write of it under way; a later App of the name ignores any object of an earlier incarnation.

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

### Storage

Measured for a model Organism of 30 Apps of 2 Workers, every minute busy in 10 histogram buckets and one Version:

| Measure | Amount |
| --- | --- |
| An hourly object (120 cells) | 4.9 KB, 17 KB inflated |
| A daily object (48 cells) | about 2.8 KB |
| 24 hours, every App | about 3.7 MB |
| 30 days, every App | about 2.6 MB |
| Writes a month | about 302,000: 13 hourly and 1 daily for each App and hour |
| Reads a month, besides those the API asks for | about 22,000, one day for each App and hour |

Widely varied durations and several Versions make objects larger.

## Considered Options

- **A counting proxy in front of each Instance.** Rejected: it would sit in the request path, and sees only what enters over HTTP.
- **Tail Workers.** Rejected: about four times the CPU of the spans, and one POST for every request.
- **SQLite on the host.** Rejected: it stays behind when organismd moves to another host, while its other state is in the bucket.
- **Storing percentiles.** Rejected: they can't be merged, as above.

## Consequences

- The memory limit is shared, not split: one App with many Workers and widely varied durations can fill it, and then other Apps' new figures are refused and show as drops.
- An App near one core, or one making many binding calls for each request, loses noticeable throughput and may want recording off.
- The last batch of a stopping or killed Instance, at most one delay's worth, can be lost.
