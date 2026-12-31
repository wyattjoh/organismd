---
status: accepted
---

# Convert an App's stored data when it is restored

workerd 1.20261229.1 reads stored data in layout 2. On data in layout 1 it starts normally, serves every App empty and overwrites what was there. ADR 0032 keeps such an App stopped; this decision gets it running again.

The layouts differ in two places of the App's Prefix. `own.json`, which says who leads a Durable Object, becomes `leader.json` with the same bytes. The alarm entries in `alarms/` become one database in `system/alarms/`. The objects' logs, which hold the data, stay as they are.

## Decision

- **organismd converts at restore, in the background.** An App in layout 1, or left converting to layout 2, is converted and then started, when workerd needs layout 2. At most four convert at once. Other Apps and the API don't wait. Until it is done the App stays refused as in ADR 0032, and `startError` says that it is converting, or why it failed.
- **The order makes every step repeatable:**
  1. Wait until no old Instance holds a lease, and read every record and alarm. Anything unexpected is refused before the first write. The App itself can write its Prefix and organismd holds what it reads in memory, so a record or lease over 4 KiB and a name over 64 KiB are refused too, and so is an App whose records and alarms take more than 256 MiB together (about 350,000 objects, or half as many when each has an alarm), before any of them is read.
  2. Record `{number: 1, convertingTo: 2}`.
  3. For each object create `leader.json`, then retire `own.json`, so one of them always holds the record.
  4. Write the alarm index, its `leader.json` last.
  5. List everything again and read the index back.
  6. Record `{number: 2}`, start the App, and delete `alarms/`.

  Nothing in the Prefix changes before the bucket acknowledged step 2, and no workerd starts before it acknowledged step 6. A run cut short is started over from step 1.
- **`own.json` is retired, not deleted.** An old workerd that finds no `own.json` starts the object empty and accepts writes that nobody sees again. It can't parse the retired body, so it closes the connection.
- **A conversion deletes nothing before step 6.** The bucket could carry out a delete late and remove what a later run wrote. The index of a run cut short is written over in place.
- **Traces of a newer workerd are refused for good**: a `leader.json` or an alarm index in an App not marked as converting, or an index that no conversion wrote. A failed request, or a lease still held, is tried again with the crash backoff.
- **A stop during a conversion lets the Bucket lease run out** instead of releasing it, and says so: a request without an answer could otherwise land on what a way back has already finished. This holds for step 6's deletes too, and at any later stop while the last attempt had failed after its first write. An App refused before the first write doesn't count.
- **organismd converts only from layout 1 to 2.** An App on its way back is refused until `organismctl` finishes it.

## The way back

An earlier organismd refuses an App in layout 2. To return to one, an operator stops organismd and runs `organismctl layout back` of the newer release, for one App or for all.

- **It holds the Bucket lease**, as organismd does: neither runs beside the other, and every write is fenced. Apps go one after another; one that fails doesn't stop the rest.
- **The order:**
  1. Wait until no Instance holds a lease, read every record, and replay the alarm index. Anything unexpected is refused before the first write.
  2. Record `{number: 2, convertingTo: 1}`.
  3. Write an entry in `alarms/` for each row of the index, and delete any others.
  4. For each object write `own.json` with the bytes of `leader.json`, then delete `leader.json`.
  5. Delete the alarm index, its `leader.json` first, and list everything again.
  6. Remove `layout` from the record, so that an organismd from before ADR 0032 reads it too.
- **A conversion to layout 2 that was cut short is undone.** The marker is then `{number: 1, convertingTo: 1}`, and `alarms/`, still whole, stays.
- **Either marker keeps every organismd away** from an unfinished App until the command is run again. It starts over from step 1. Nothing in the Prefix changes before the marker is known to be stored; a write without an answer is settled by reading the record again.
- **The App can write its Prefix**, so an App whose records take more than 1 GiB of memory is refused, and at most 1 GiB is read, unpacked and held of the index, which may be one database only. That database must hold nothing but the table and indexes that workerd makes: SQLite would run what another schema computes, for longer than any time limit it checks.
- **A run with an unfinished App lets the lease run out** instead of releasing it, as an unfinished conversion does.
- **One risk is left, in both directions:** a request got no answer, and the bucket carries it out only after the lease has run out and a later run has finished. A request of a failed attempt also counts, when organismd's next attempt succeeded: then organismd releases the lease at its next stop as usual. A late write can retire an `own.json` that a way back restored, because the same bytes have the same ETag, or create a `leader.json` that it deleted. A late delete can take away a `leader.json` after a newer organismd converted the App again, or an entry in `alarms/` that a second way back wrote again under the same key. Nothing here can tell. The client never sends a delete without an answer again; it does so only after the store answered with an error, such as 503.

## Consequences

- **The update to workerd 1.20261229.1 converts every App** at the first start of the organismd that pins it.
- After step 2 an older organismd refuses the App.
- An App is down while it converts. In a local test 10,000 objects took 12 seconds.
- A stop waits up to 5 s for the requests under way. The next start goes on, but if an App was unfinished it first has to wait until the lease has run out, 35 s by default.
- **"changed during the conversion"** means that an old workerd ran on the App meanwhile. It needs a repair by hand, described in [the operating skill](../../skills/operate-organism/references/daemon.md).
- The end-to-end tests run `storageCredentials` `shared`, and `prefix` on SeaweedFS. They can't run `prefix` on MinIO or AWS, or `bucketPerApp` on R2, here.
- An unfinished delete is not converted but finished, in layout 1 or half-way between the two.
