---
status: accepted
---

# Count each App's requests from workerd's spans, in organismd

organismd knows whether an App runs and how much memory it takes, not how many requests it answered, how many failed or how long they took. Recording is on by default, with an off switch for each App.

## Decision

- **Capture through workerd's OTLP export.** The App Config turns tracing on and exports over HTTP to a Unix socket organismd serves, one for each Instance, in a private directory outside `dataDir`. The socket says which App and Version a batch is from; the spans are not trusted to name either. Under Landlock the Instance gets `LANDLOCK_ACCESS_FS_RESOLVE_UNIX` on that directory alone. A grant on the socket file stops working once the socket is recreated, and a missing grant fails without a word.
- **Out of the request path.** workerd sends batches on its own, so a slow or absent receiver fails no request. The receiver still must never stall, since a stuck one costs the App the most memory: it reads a batch, answers, and decodes afterwards, and refuses what it can't take.
- **A batch delay of 100 ms**, which in the memory measurements cost far less than 1 s and still exported every request at a steady rate.
- **Counting is organismd's.** A cell for each App, Worker, Version and minute holds the count, the count by trigger and by status class, the errors, and a histogram of durations. Only a Worker's invocation spans are counted. No URL, header or stack trace is copied or kept, and of an exception only its type and a cleaned message (see [Errors by type](#errors-by-type)).
- **Histograms, not percentiles.** Bucket `i` holds the durations in (2^(i/8), 2^((i+1)/8)] microseconds, sparse, so two histograms merge exactly by adding and any percentile of any range is within about 4.5%. Percentiles of minutes can't be combined into those of an hour.
- **Bounds.** An Instance is untrusted. Batches are capped in size, connections and number waiting, and decodes in number. Bodies share 64 MiB across Instances, one of which holds at most 24 MiB, and an Instance holding 4 MiB or more takes none of the last 16 MiB. The bytes are taken as they arrive, at most 256 KiB ahead, not from `Content-Length`, so a declared length holds nothing. Bytes really sent can use up all but that reserve for those sending much, and the reserve itself when several Instances each take their 4 MiB of it. Waiting is bounded by those bytes, with room for the 16 exports workerd makes at once and a few more: a bound of 8 batches counted a quarter of the requests of an App making 50 binding calls a request. At most 8 Versions of an App are counted apart in an hour, the rest as `other`. All Apps together have 64 MiB of metrics memory, by an estimate of about 100 bytes a cell and 6 a histogram bucket, so about 160 to 340 bytes a cell; past it no cell is made or grown, and what would have been counted is counted as dropped. Only a minute holding drops is still made, at most 1,440 for each App. Minutes older than 24 hours go.
- **Small cells.** A minute's cell names its Worker and Version by ids into a table each App keeps them once in, freed as the minutes naming them go; an App has at most 65,536 names at once, and a cell needing one more is refused and counted as dropped. Counters are 32 bits and stop at their largest.
- **Reads are bounded too.** A read copies at most an hour of minutes under one hold of the lock, and answers nothing for an incarnation deleted meanwhile. Two reads are answered at once, one for each caller (an API token, or the Unix socket's callers together), and made off the async threads; a read waits 10 s for its place, then is refused with 503 and `Retry-After`. A place is held until its body is sent or dropped, and a body has 30 s: past that it is dropped and the answer ends short of its `Content-Length`.
- **Since when.** An answer's `since` says from when figures were kept, so that idle time reads as no traffic and only earlier time as no data. It is the earliest of when organismd began to track the incarnation (at a start or a first launch) and the first figure it holds, and it is written into each stored object, so a restart does not move it later. Tracking makes an empty minute, so an App that never counts anything has an object to carry it. Times within the range when recording was off are not kept. An answer too large for all its hours starts `since` at the oldest hour it holds.
- **Figures belong to an incarnation.** Deleting an App removes them, in memory and in the bucket, and an App created again under its name starts from nothing.
- **CPU and memory per Instance.** The sampler that already reads each Instance's cgroup CPU time every 5 s reads its memory in the same step, and the two are kept by the minute as a sum, a number of samples and a maximum, so hours merge exactly. An Instance is named by its generation, and a restart under it goes on in the same series unless its Version or Ceiling changed; the two Instances of a Roll are never added together. At most 16 Instances of an App are kept in an hour, a further one not at all, within the same 64 MiB (about 40 bytes a minute of one Instance). It doesn't depend on request recording. Without a cgroup there is no entry, rather than zeros.
- **Kept in the bucket.** `GET /apps/{name}/metrics` serves 24 hours of minutes from memory, and 7 or 30 days of hours from the bucket (see [Storage](#storage)).

## Errors by type

Each error counted in a cell has exactly one type, so the types add up to the errors: the exception's type; else workerd's outcome (`exceededCpu`, `canceled`, …); else, for an `ok` outcome with a 5xx, `HTTP 5xx`. Each invocation counts its own error once: a caller that lets a service binding's exception through is one error and its callee another. Over RPC, workerd reports the callee's invocation as `ok`, so only the caller counts.

What workerd 1.20261229.1 sends, measured: an `exception` event on the invocation's span with `exception.type`, `exception.message` and `exception.stacktrace`. With a recent compatibility date the type is the error's `name`, which is App text of any length; with an older one it is `Error` for any class but JavaScript's own. A thrown string or number has type `Error` and itself as the message. A span can hold several events (a rejected `ctx.waitUntil` beside the handler's throw), in the order they happened, with nothing to mark the one that ended the invocation: **the last is taken**, which is wrong when background work fails after the handler threw. Outcomes that end an invocation from outside could not all be provoked: a heap overflow crashes stock workerd, and it enforces no CPU limit.

**A type is App text.** It is shown only when it is an outcome, `HTTP 5xx`, or a class name: ASCII letters, a capital first, ending in `Error` or `Exception`, at most 40, which JavaScript's and the DOM's own all are. Anything else is `other`. An App can still choose such a name, so a few words can reach every reader through it.

**A message is cleaned in the decoder, before anything is queued, logged or stored**: only its first 1 KiB is looked at (a word the cut splits is dropped); quoted text (to the end when unclosed, or when it is not clear which mark closes it, as with JSON quoted in a message; with any word touching its end), URLs, emails, paths, `key=value` and `key:value`, numbers, identifiers and long or mixed tokens are replaced, control characters removed, and the rest cut to 120 characters. One pass, no backtracking. **Cleaning is best effort**: a bare word (`no such user bob`), a host name without a scheme, the words between the spaces of a path, what follows a possessive plural inside single quotes (`'the boys' secret'`) or a short secret of letters alone stays. So only an admin reads messages (the Unix socket and admin tokens, `Principal::reads_error_messages`); observers, the console among them, and deploy tokens get types and counts, and their reply has no `messages` key.

Both are kept per App and hour, for the whole App: at most 20 types and 50 messages, the rest `other`, within the 64 MiB, where an error with no room is counted as `other`. A range takes the hours that begin in it. One reply lists at most 100 types and 100 messages and sums the rest as `other`. They are stored with their hour in both rings, as a field older objects lack; an older organismd ignores it and leaves it out when it writes the period again. So a message is kept for the 24 hours of memory and then until its hourly or daily slot is overwritten, up to 31 days of daily objects (longer for an App that stops being written to), and goes when the App is deleted. Stack traces are never read.

## The off switch

The App setting `recordRequests` (default true) is taken by a create, a PATCH, a Commit's settings, `organismctl app update --record-requests` and the provider's `organism` key. Off leaves the socket out, and with it the tracing, the router's `test` entrypoint and the receiver, rather than sampling nothing, so an App pays nothing for it. A change Rolls the App and leaves its App Config Version alone. The metrics route says `recording: false` and still answers what was counted before; it says `unrecorded: true` while a recorded App runs an Instance whose socket could not be bound. workerd warns of dropped spans at most once an hour, so a warning marks `dropped.exporter` for the hour after it too. The Registry record holds the field only when it is false, so an older organismd still reads every other App; it skips the record of one that turned recording off, which is why recording is turned back on before a rollback.

## Storage

- **Outside the App's Prefix**, which the App's own credentials can write: `_organism/metrics/<app>/`, written through the fenced Bucket, so nothing is written after the lease is lost.
- **Two rings of fixed keys for each App**: 25 hourly objects of minute cells (`hour-00` to `hour-24`, the hour since the Unix epoch modulo 25) and 31 daily objects of hourly cells (`day-00` to `day-30`), so an App never holds more than 56. Overwriting is the cleanup. No bucket lifecycle rules, which not every store enforces.
- **What can be lost or left.** Cells past an object's limits (some thousands in one hour, with very varied durations) are left out of it. A write that times out may still be applied by the store later: it can put back an object of a deleted App, which no later App reads, or an older copy of an hour. With the clock off by more than a ring (25 hours), newer hours can be written over.
- **Later fields.** The object and each minute or hour in it have named fields, so a field added later takes a default where an older object lacks it and is ignored by an older organismd, which leaves it out when it writes that period again. The format byte is raised only for a change an older organismd must not write over. A cell and an Instance entry are positional and don't grow.
- **A clock set back.** An hourly object up to a ring ahead of the clock is neither read nor written over; it is loaded when its hour comes. A daily slot holding another day is written over, a later one too: a clock far ahead makes such an object, and a clock 31 days or more behind meets a good one and writes over it.
- **A clock that jumps forward** by more than 24 hours empties memory, while the stored hours stay marked as loaded. Once the clock is right again, the next save rewrites the current hour from what was counted since, replacing the fuller object. The 24-hour answer then reads the lost hours as idle. A clean stop saves what changed, so only stopping organismd with SIGKILL, after correcting the clock and before that save, keeps the stored hour.
- **An object** is four magic bytes, a format byte and zlib-compressed JSON that names its own hour or day, the histogram scale and the App's incarnation, and each Worker and Version once. A minute or hour holds its cells, its drops and each Instance's CPU and memory as sums, numbers of samples and maxima. A reader ignores one that doesn't match or doesn't decode, and it is overwritten only when its slot's turn comes. One of a newer format is never overwritten: organismd leaves it, saves the rest and logs it once for the App. A 24 hour answer that lacks a newer hour says so, as does a longer one that reads a newer day. At most 4 MiB is read, inflating to at most 16 MiB and 65,536 cells and Instance entries.
- **One writer for all Apps.** What changed is saved about every 5 minutes, different Apps at different times in that interval, at most 4 at once. An hour is copied under the metrics lock and encoded and written outside it. Nothing is copied before it is about to be written, so a slow or failing bucket queues nothing: the hour stays marked, is retried with backoff and is written as it then is. A clean stop waits up to 1 s for the batches the receivers had taken, then for the writes under way and saves what changed, within 5 s for all Apps.
- **Days are built from complete hours.** Five minutes after an hour ends, its minutes are added up and written into its day, replacing what the day held of that hour, so doing it again changes nothing. A day object is read before it is written.
- **Loading before writing.** At start the 25 hourly slots are loaded into memory in the background, newest first, while Apps serve and count. An hour is written whole, so no App's hours are written until they are loaded, and each is merged once: a restart neither loses nor doubles what was saved. Complete hours found there are rolled into their days, so an hour that the last run stored but did not roll up is not lost, however long organismd was down. An hour that memory holds only in part (older than 24 hours, or refused by the memory limit) is not written again; after a refusal at load, what is counted in that hour afterwards is lost at a restart. Before writing hourly objects, organismd tries to write the hours still to be rolled up to their days, as one may take their slot; if that fails, or at a stop, which writes no day, the hour 25 back can be lost should the process end before a later try.
- **Longer ranges** are read from the daily objects when asked, at most 31, under the same two places as other reads. For the last 24 hours, whichever of the stored day and memory counted more of an hour is answered.
- **Deleting the App** deletes its Prefix under `_organism/metrics/` in the same retried cleanup as its deploy history, after any write of it under way; a later App of the name ignores any object of an earlier incarnation.

## Cost

Recording on against off, at the shipped batch delay of 100 ms, the medians of 6 runs on x86-64 Linux:

| Added by recording | Small request | 50 binding calls a request |
| --- | --- | --- |
| CPU per request, steady rate | 0.04 ms | 1.4 ms |
| Median latency, steady rate | 0.02 ms | 1.5 ms |
| Throughput, flat out | 19% less | 35% less |
| Memory, flat out | 8 MiB | 15 MiB |

Under a 256 MB memory limit over 5 minutes, small requests at 500 a second peaked at 221 to 225 MiB against 219 to 220 without recording, and requests with 50 binding calls and an 8 KB URL at 100 a second at 251 to 253 MiB against 241 to 242. No Instance was killed either way, but the second leaves little room: **an App that makes many binding calls and runs near its memory limit should get more memory, or turn recording off.**

**Counts are exact only below saturation.** workerd's export queue has a fixed size, and it drops spans when the queue is full. Flat out, measured at a batch delay of 1 s, as few as 12% of the spans of requests with large URLs or many binding calls arrived. organismd can't count what never arrived; it can only say that workerd reported dropping.

### Storage

Measured for a model Organism of 30 Apps of 2 Workers, one Version, every minute busy in 10 histogram buckets with varying counts and each App's Instance sampled:

| Measure | Amount | Without CPU and memory |
| --- | --- | --- |
| An hourly object (120 cells, 60 Instance minutes) | 4.9 KB, 22 KB inflated | 3.6 KB |
| A daily object (48 cells, 24 Instance hours) | 2.8 KB | 2.2 KB |
| 24 hours of hourly objects, every App | about 3.5 MB | 2.6 MB |
| 30 daily objects, every App | about 2.5 MB | 2.0 MB |
| Writes a month | about 302,000: 13 hourly and 1 daily for each App and hour | the same for busy Apps |
| Reads a month, besides those the API asks for | about 22,000, one day for each App and hour | the same |

Against the spec's estimate of 17 MB for 24 hours, 9 MB for 30 days and about 280,000 writes a month, what is stored is about a fifth to a quarter of the size and the writes are about 8% more.

Under cgroup limits a running App is sampled whether or not it serves anything, so an idle one writes as often as a busy one. Widely varied durations and several Versions make objects larger.

## Considered Options

- **A counting proxy in front of each Instance.** Rejected: it would sit in the request path, and sees only what enters over HTTP.
- **Tail Workers.** Rejected: about four times the CPU of the spans, and one POST for every request.
- **SQLite on the host.** Rejected: it stays behind when organismd moves to another host, while its other state is in the bucket.
- **Storing percentiles.** Rejected: they can't be merged, as above.

## Consequences

- The memory limit is shared, not split: one App with many Workers and widely varied durations can fill it, and then other Apps' new figures are refused and show as drops.
- An App near one core, or one making many binding calls for each request, loses noticeable throughput and may want recording off.
- The last batch of a stopping or killed Instance, at most one delay's worth, can be lost.
