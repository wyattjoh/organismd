---
status: accepted
---

# Copy Durable Objects through a copier Instance

`organismctl do <app> export <Class> --out <file>` writes every object of a class, with its tables, keys and alarm, to a file. Only workerd reads back all that it stored: a Durable Object's database is a snapshot and a log in the bucket, under ownership records that workerd keeps. The App's own code can't be asked to read it either, since a class exposes only what it was written to expose, and runs its constructor and alarms when it is opened.

## Decision

- **A copier Instance reads the objects.** organismd stops the App, and starts stock workerd on the same Prefix with a Config of its own. That holds one Durable Object namespace with the class's recorded uniqueKey, served by organismd's `copier.js`, and none of the App's modules, bindings, secrets or crons. So the objects open as they are, and no App code runs.
- **The App is down for the whole copy.** An App and a copier that overlap form one Cluster, and nothing in workerd fences their two Configs: a request for an object the App leads is forwarded to the App's class. The copier therefore starts only once the App's Instance is known to be reaped, and the App only once the copier is. If that can't be confirmed, nothing starts until no lease in the Prefix is valid.
- **It takes the App's place on its ports**, its addresses' included, and answers 503 there. Tailscale Services and the App machine keep their targets, so no device is renamed and no certificate is issued again.
- **A task of organismd's owns the copy**, not the request that asked for it. However the copy ends, it stops the copier, clears the mark and starts the App.
- **Whatever can't be carried refuses the export**, by the object's ID and the name of the table or key. Nothing is skipped. Every object is opened once before the file begins, for the exact count in its header and to find most refusals early.

## The copy mark

Before the App stops, its Registry record gets `copying`: a random ID, the class and the operation. It goes once no copier can run.

An organismd that crashes during a copy may leave the copier running (on macOS, where a child outlives its parent), and always leaves the copier's leases. The next organismd finds the mark and holds that App alone: it neither starts nor deletes it until every lease in its Prefix has lapsed. Then it clears the mark and starts the App, since an export changes nothing in it. The operation is recorded because that doesn't hold for every copy.

An older organismd refuses a record with a field it doesn't know. It skips the App, which then is neither started nor listed, rather than starting it beside a copier. `organismctl layout back` refuses such an App by name.

## Alarms

The copier gets the due alarms of the class it hosts, unasked. Other classes' alarms wait, as no live node serves them. What its `alarm()` does decides whether the App still has the alarm afterwards. Measured with workerd 1.20261229.1:

| The handler | The alarm afterwards |
| --- | --- |
| is missing | gone, never run |
| throws, or aborts the object | gone after 7 runs, in under 3 minutes |
| sets the alarm again and returns | kept, at another time: a past time is stored as now |
| never returns | kept, at its exact time |

So the handler notes its `scheduledTime`, which `getAlarm()` no longer gives while it runs, and never returns. With 1,000 overdue objects held like this, each alarm ran exactly once in the App afterwards, at its own time.

workerd cuts a handler off after 15 minutes and, by its source, gives the alarm up after seven such runs. That count is kept in memory only, so organismd replaces a copier that is ten minutes old, between two objects. An object with a due alarm that takes longer to read than what is left of the 15 minutes can still fail the export.

## The sandbox

The copier always gets the network of an Instance behind an Outbound filter, whether or not its App has one: of the TCP ports, only the bucket endpoint's and its peer's. An Instance without a filter may connect to nearly every port, because its Workers make their own calls. The copier makes none, and it reads data that an App wrote. It gets no filter either, and in its Config both Workers' outbound service is the one that answers 503, which also holds with `sandbox.mode` `none`.

## Nothing is staged on the host

The file goes to the client as it is read, a few chunks ahead at most. Staging it first would end the outage sooner for a slow client, but needs room on the host for a whole class and leaves the App's data there unencrypted after a crash. So **a slow connection makes the outage longer**, and a client that takes nothing for 60 seconds ends the export.

Exporting a class of 208 MiB took organismd to a peak of 43 MiB of memory and `organismctl` to 29 MiB, in a debug build. An earlier prototype of the copier, against a store on the same machine, read 1,000,000 rows in 5.9 s and 1.08 GB in 4.5 s, and opening that larger object on an empty disk took 9 s. Read these as magnitudes.

## Considered Options

- **A route in the App's own Worker.** Rejected: it needs a change to every App, and its constructor and alarms go on changing what is being read.
- **Read the bucket in organismd.** organismd replays workerd's logs to go back to an earlier Layout ([ADR 0033](0033-convert-stored-data.md)). Rejected here: values in key-value storage are V8's serialization, which only workerd reads back, and every change of workerd's storage format would reach the export.
- **Copy beside the running App.** Rejected: see the decision above.
- **Copy V8's serialized values as they are.** Rejected: workerd doesn't let a Worker read them, and whoever reads the file would hand bytes from outside to V8's deserializer.

## Consequences

- An App is down for as long as the copy takes, and then for a start. Progress is shown in `organismctl status` and by the command.
- Changes of the App answer 409 meanwhile. A DELETE ends the copy and deletes the App.
- A deploy token that allows `operator` can now take its Apps down. Until now `operator` alone could not.
- Opening an object writes an ownership record to the Prefix. The App's data stays the same, the bucket's bytes don't.
- The copier runs under the App's Ceiling, so a class with very large values can need more memory to be exported.
- The file holds the App's data unencrypted. `organismctl` creates it with mode 0600, and its digests catch damage, not tampering.
