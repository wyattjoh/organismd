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
- **Only layout 1 to 2.** An App on its way back (`{number: 2, convertingTo: 1}`) is refused until `organismctl` finishes it.

## Consequences

- **Nothing converts yet**: the pinned workerd is still 1.20261201.1, which reads layout 1.
- After step 2 an older organismd refuses the App.
- An App is down while it converts. In a local test 10,000 objects took 12 seconds.
- A stop waits up to 5 s for the requests under way; the next start goes on.
- **"changed during the conversion"** means that an old workerd ran on the App meanwhile. It needs a repair by hand, described in [the operating skill](../../skills/operate-organism/references/daemon.md).
- The end-to-end tests run `storageCredentials` `shared`, and `prefix` on SeaweedFS. They can't run `prefix` on MinIO or AWS, or `bucketPerApp` on R2, here.
- An unfinished delete is not converted but finished, in layout 1 or half-way between the two.
