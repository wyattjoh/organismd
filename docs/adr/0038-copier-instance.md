---
status: accepted
---

# Copy Durable Objects through a copier Instance

_Amended 2027-01-01: an import writes such a file into a class the same way (see [Amendment](#amendment-the-import)). Amended again the same day: a copier Worker [exports from Cloudflare](#amendment-the-copier-on-cloudflare)._

`organismctl do <app> export <Class> --out <file>` writes every object of a class, with its tables, keys and alarm, to a file. Only workerd reads back all that it stored: a Durable Object's database is a snapshot and a log in the bucket, under ownership records that workerd keeps. The App's own code can't be asked to read it either, since a class exposes only what it was written to expose, and runs its constructor and alarms when it is opened.

## Decision

- **A copier Instance reads the objects.** organismd stops the App, and starts stock workerd on the same Prefix with a Config of its own. That holds one Durable Object namespace with the class's recorded uniqueKey, served by organismd's `copier.js`, and none of the App's modules, bindings, secrets or crons. So the objects open as they are, and no App code runs.
- **The App is down for the whole copy.** An App and a copier that overlap form one Cluster, and nothing in workerd fences their two Configs: a request for an object the App leads is forwarded to the App's class. The copier therefore starts only once the App's Instance is known to be reaped, and the App only once the copier is. If that can't be confirmed, nothing starts until no lease in the Prefix is valid.
- **It takes the App's place on its ports**, its addresses' included, and answers 503 there. Tailscale Services and the App machine keep their targets, so no device is renamed and no certificate is issued again.
- **A task of organismd's owns the copy**, not the request that asked for it. However the copy ends, it stops the copier, clears the mark and starts the App.
- **Whatever can't be carried refuses the export**, by the object's ID and the name of the table or key. Nothing is skipped. A facet's database is a lane of its own in the object's log, which no Worker but the object's own can list, so organismd reads the names of the lanes from the bucket itself. Every object is opened once before the file begins, for the exact count in its header and to find most refusals early.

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

## Amendment: the import

Added 2027-01-01. `organismctl do <app> import <Class> <file>` writes an exported file into a class. It uses the same copier, ports, sandbox and mark. What differs is that it changes the App's data, so it must never leave half of it to be served.

### The file is checked before the App stops

The file is staged on the host after all: organismd takes the whole upload into an unnamed file under `dataDir`, which the kernel frees however organismd ends. So a slow connection no longer makes the outage longer, a cut or damaged file never stops the App, and the file can be read twice. The file is untrusted, since any token with `operator` may send one. `organismctl` runs the same check before it sends anything.

The check also finds the largest row or key-value value, and with it the memory the import needs: 160 MB and 19 MB for each MiB of that element, at least 256 MB, as measured with workerd 1.20261229.1. A large schema needs more: 72 MB for each MiB of it, and 1 MB for every 16 entries. Under a smaller Ceiling the import is refused with that figure. Otherwise the kernel would kill the copier halfway, and the App would be held.

Amended 2027-01-01: that need is too low for a large object. A rehearsal with rows of 1 MiB saw the copier use 1.0 to 1.4 GB and be killed at 1024 MB on a 755 MB object. The cause isn't known and nothing checks for it: give an App with an object of several hundred MB 2 GB or more for the copy.

### The rehearsal

With the App stopped, organismd first refuses a target object that has facets, as an export does. Then the copier tries every schema and every key-value entry in an object of its own, and rolls each back. Then it looks whether the target objects are empty. So all of these refusals come before the first write, and after one the App starts as it was. The rehearsal's object has a namespace of its own in the Prefix, and its files are deleted once the copier is gone.

**Rows are not rehearsed.** That would write the whole class twice, with the App down for both. An export's rows come from SQLite, and are written with foreign keys and CHECK constraints off and read back to compare, so mostly a file that was changed by hand fails there. Such a failure holds the App.

### `writing`, and who may end an import

Before the first object changes, the copy mark gets `writing`: a digest of what the import writes and where, the number of objects, and how many are whole. The client is told first, so that it never reports that nothing was written when something may be. Nothing is written until the bucket has acknowledged the mark, and a client or token that went meanwhile still ends the import: `writing` is then taken back.

- **Without `writing`** nothing has changed. A client that leaves, a refusal, a dead copier or a restart of organismd ends the import, and the App starts. A repeat of a failed import finds `writing` already there, so the App stays held.
- **With `writing`** organismd finishes the import and starts the App, whatever the client or its token does. Ending it there would hold the App although organismd has the whole file.

Objects are written one after another. One that takes several requests carries the import's ID under a reserved key until its last, so at most one object is half written.

### An App held after a failure

If an import fails after `writing`, the App stays stopped, and `startError` says why. Starting it would serve some objects as missing, and the App would create them anew. There are three ways out:

- **The same import again.** The digest tells that it is the same. It goes on after the objects known to be whole.
- **A discard.** It empties the half-written object, keeps the whole ones, and starts the App. Emptying all of them could throw away hours of work.
- **Deleting the App.**

Nothing brings back what `--replace` overwrote. A held App takes two changes, each recorded without a Roll: of `memoryMb`, because a lack of memory may be what failed, which the next import uses, and of `protect`, because a protected App can be deleted only once that is off.

### What can still fail after the first write

- A full-text index over a view or over generated columns. Its size can't be told from the rows in the file.
- An index over an expression, which can be larger than its table.
- A row that only SQLite refuses.

workerd cuts off a transaction that takes more than about 30 seconds or changes about 1 GiB, and an index built at the end is one transaction.

## Amendment: the copier on Cloudflare

Added 2027-01-01. `organismctl cloudflare export <Worker> <Class>` writes the same file from a Worker on Cloudflare. No organismd takes part, and there is no way to read an object's storage from outside, so the command deploys a copier in the Worker's place and then the Worker's own versions again. Each App moved from Cloudflare needs the command once per class.

**Code swap**, not a route in the Worker, for the reason above. A test on a scratch Worker showed that swapping a class's code and back keeps all data, if:

1. both deployments use code update mode `immediate`;
2. the copier has an `alarm()` that sets the alarm again 20 seconds later. Without a handler the alarm is lost. One that never returns, as the local copier's, was not tried there;
3. every object proves which code it runs before its data is trusted, as the Worker and each object switch separately, seconds apart. The Worker reaches objects only by an RPC method no Worker is expected to have, so one still on the Worker's own code fails without running its handlers;
4. the recorded versions are deployed again once the swap was sent, whatever happened, as a deploy reported as cancelled had gone live. That happens only over the copier's own deployment, which is looked for right before each write and known by its ID (or, if Cloudflare didn't answer it, by the copier's version having all the traffic). Anything else that is live stays, a split with the copier in it included: the command changes nothing more, says what is live and which versions it left, and prints the command that restores. The live versions' bindings are read, so that another copier isn't taken for somebody's own code. Cloudflare takes no deployment on a condition, so somebody else's can still come between the last look and the swap or a restore. Nothing is copied until the list of deployments shows that the copier went over the recorded one. What somebody else deployed and isn't live any more is named, with the command that deploys it, and the exit code is 1. The command doesn't deploy it by itself: an earlier design did, and each rule for whose deployment was whose could undo what an operator had just done. While the deployments can't be read, or have no IDs, nothing is deployed: the command asks again for up to a minute, then says that the Worker isn't restored and prints the command that does it. That command replaces whatever is live, so the printed text and the docs ask for a fresh look first, and for a decision before somebody else's deployment is replaced. Nobody may upload or deploy to the Worker while an export runs.

So an alarm that falls due during the copy runs in the Worker at a later time than it was set for. The file has the time the copier first saw, while the object stays in memory.

**Signed requests.** The copier is reachable on the Worker's public URL, and the original Worker may still answer there while deployments switch. The command makes an Ed25519 key pair for each run, and the copier's version has only the public key, as a plain-text binding. Each request carries a signature of its path and body. Anything else gets a plain 503 and reaches no object. The object checks the signature again, and that the request names it: another Worker with a binding to the class calls it directly, and the run's ID, which every answer shows, is no proof. The copier has no secret of its own, so nothing of a run can be carried into a later version of the Worker.

**Our own IDs in the file.** Cloudflare doesn't say what key its IDs are made with. The header's `uniqueKey` is `cloudflare:v1:<worker>:<class>` and each object's ID is derived from its name under that key, so the format and the importer stay as they are: `import --names` checks each name against its ID, and an import without names is refused by the key. Only named objects are in the file, and facets are not detected.

**Pages of 1 MiB**, as an object there has 128 MB of memory, in which a page is held several times over.

**The copier is never the latest version while anything is live**, where that can be done. Cloudflare deletes neither a live version nor the latest one (409, code 10339), so the copier would stay the latest after the restore: `wrangler secret put` is refused, `wrangler versions secret put` builds on the copier, and the next deploy takes the latest version's secrets. So the command uploads the latest version again (a stand-in: same modules and settings, every binding inherited from it) once as a trial, then the copier, then the stand-in again, which is checked, by its ID, to be the latest before anything is deployed. Before each upload the latest version has to be exactly the one this command expects, by its ID. If it is another or can't be read, or an upload got no answer, the command uploads and deletes nothing more, and names what it left. An upload that comes between that look and the next upload isn't noticed: the stand-in then hides it as the latest version, though it isn't lost. A kill after the swap therefore leaves the Worker's own code as the latest. Where the version can't be uploaded again (static assets, containers, no modules, unrun migrations, or a refused upload), the command refuses unless `--leave-copier-latest` is passed, and then says to deploy from source before anything else. While a copier is live, `npx wrangler deploy` can fail for a Worker on legacy migrations (code 10074), probably since wrangler sends the migrations that come after the tag Cloudflare reports for the Worker. So the advice is to restore first. A field of the read version that the command doesn't know refuses nothing, since Cloudflare's answers differ from its schema and that could block every export: the stand-in is made without it, and the command names it before the prompt and at the end.

**Restoring** deploys with `?force=true`, as does the swap: without it Cloudflare refuses a version whose secrets differ from the latest's (code 10220). `wrangler versions deploy` has no way to force, so the command prints only a `curl` command.

A check against Cloudflare on 2027-01-01 showed: the upload is also taken from a Worker on legacy migrations, a token with Workers Scripts: Edit is enough, the data arrived complete, the Worker was restored after Ctrl-C, a 300 MB object was copied, and alarms ran about 20 seconds late. A second check the same day ran the command without a proxy: the stand-in stayed the latest version, the copier's versions were deleted, `wrangler versions secret put`, `wrangler deploy` and a second export worked afterwards, the printed `curl` command restored the Worker after a SIGKILL, a Worker with static assets was refused and `--leave-copier-latest` exported it, and the file was imported. An export after the objects began to check the signature themselves worked too. Not tried there: queues, crons, mail, Workflows, `--url`, split deployments, and somebody else's upload in the middle of an export. Somebody else's deployment during the copy stayed live.
