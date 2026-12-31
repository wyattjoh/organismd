# organism-migrate

**Owner:** the organismd maintainers.

**Exit condition:** the celld deployment has cut over to workerd (ORG-191) and no Registry
holds a `Runtime::Celld` record.

**Removal task:** delete this tool (`tools/organism-migrate`, its CI and
`devenv test` step in `.forgejo/scripts/test-shard.sh` and `devenv.nix`), and
delete the `Runtime::Celld` variant with its Registry decode and refusal paths
(`src/registry.rs`, `src/supervisor.rs`, `src/config.rs`'s celld refusal).

CI and `devenv test` build the tool and run its tests
(`run_migrate_tool` in `.forgejo/scripts/test-shard.sh`). The `tests/export.rs`
fixtures need the pinned celld and run only where one is available (see
Disposable fixtures).

This standalone workspace is for the celld-to-workerd cutover, not part of the
`organismctl` distribution. **This is not a complete cutover tool.** It exports
legacy App data, installs and verifies the supported workerd layout, and
publishes a versionless workerd Registry stub. The stub reserves the App but
starts no Instance; the Stack redeploy is a separate cutover step.

## Export

Use a stopped Organism and a stopped celld fleet. This increment reads one App
whose Prefix and prior Registry record share a Bucket. All celld Nodes found
for that App must have expired leases and either a sealed folded log or none.
A Node with no log (a single-Node App, whose celld never opens a fleet log and
acks every write from the bucket) is complete, as in celld's takeover gate. An
open or recovering log, a live lease, a node-log data-loss incident, or log
objects under a Node whose lease records no log are refused.
Restore plans from the initial inventory and reads each LTX object at its
recorded ETag. Export checks the App Prefix and Registry again before
publishing. Those checks do not replace stopping the daemon and Nodes.

Use the standard AWS credential environment variables (not command-line
credentials) with an explicit S3 endpoint. Run `organism-migrate export --help`
for the arguments. HTTP is accepted only on IPv4 loopback for the disposable
fixture. The destination must be a new directory in a trusted parent. Its
mode is 0700; the SQLite files, KV payload files, and manifest are 0600. Keep the entire Export
and any interrupted staging directory out of Git and logs. The command does
not write a logical plaintext dump to disk.

`manifest.json` is published last and is required to accept an Export. Its
version-2 cell entries identify the celld cell and local SQLite file and record
per-table row counts, the exact SQLite byte digest, and the logical SHA-256
digest. The logical digest covers the SQLite schema, user/application version,
and typed, length-framed values in binary order within each table, including
SQL-addressable rowids. The Registry digest covers the original bytes without
storing the Registry body locally. The manifest records each referenced
external KV value's local file, size, and SHA-256. It also inventories legacy
R2 objects by source and destination key, size, body SHA-256, and metadata
SHA-256 (original ETag, version, last-modified time, and S3 attributes). R2
bodies are streamed for the digest, not saved in the Export; keep the exact
source objects available for server-side copy. A partial publication without
a manifest is not usable.

Export refuses facets, legacy TEXT values in celld's internal storage KV
(reporting the count, not the values), unsafe decoded R2 keys, and any
non-terminal Workflow ledger. Drain Workflows before sealing celld. Pending alarms are
preserved in the SQLite images; no workerd alarm index is written.

## Offline object snapshots

Keep the Organism and both runtimes stopped. Use the same Bucket and App as
`export` (shared-Bucket layout), the names of the original hosting Workers,
and an independently recorded SHA-256 of the exact `manifest.json` bytes:

```sh
organism-migrate import --endpoint "$ENDPOINT" --bucket "$BUCKET" --app "$APP" \
  --from "$EXPORT" --manifest-sha256 "$MANIFEST_SHA256" --script "$LEGACY_WORKER"
organism-migrate verify --endpoint "$ENDPOINT" --bucket "$BUCKET" --app "$APP" \
  --from "$EXPORT" --manifest-sha256 "$MANIFEST_SHA256" --script "$LEGACY_WORKER"
```

Repeat `--script` for co-hosted Workers. The actor ID must match exactly one
candidate namespace, derived as in ADR 0025. Keep the Export in a trusted
parent. The reader opens the 0700 directory and its 0600 single-link files
without following symlinks and checks the manifest, image and logical
checksums. It also restores from the current sealed legacy inventory and
compares every cell, referenced KV payload, and R2 object before acquiring the
Bucket lease. The staged copies are private. The manifest limit is 16 MiB
and the input image limit is 256 MiB per cell. Version 1 remains readable
for ordinary Durable Object snapshot Exports; re-export before migrating
bundled data.

`import` takes the daemon's `_organism/lease.json` lease (`--lease-ttl-seconds`
must match its configuration, default 30) and uses its renewal and fence.
It uploads and reads back a gzipped workerd snapshot, then creates
`own.json` for an opened, unowned epoch under `<app>/v1/do/<namespace>/<actor>/`.
For actors with pending alarms it then creates the matching index entry. Data
writes are create-only. Before the Registry stub is published, an offline
retry reuses matching records and can repair a missing index entry; conflicting
snapshots, owners or index entries are never replaced. A failed import may
leave partial results and the lease may remain active until expiry. Do not
start an App on partial results. After publication, an exact retry verifies
but does not recreate data. `verify` is read-only and requires both the
original legacy data and the exact offline destination and Registry handoff;
run it before starting workerd, which can change the destination.

The converter keeps user SQL and opaque Durable Object KV blobs, changing
only the internal storage schema. It validates stored actor names against
preserved IDs. A pending ordinary Durable Object alarm keeps its original Unix
millisecond deadline, stored as signed Unix nanoseconds in the SQLite snapshot.
Retried alarms, ambiguous or inconsistent alarm/wake records, and deadlines out
of range for workerd are refused. Facets and unsupported encodings are refused.
A reserved celld `.cron:<script>` cell for a supplied `--script` is verified
against the Export and retained in the legacy layout. It produces no workerd
snapshot, owner, or pending tick. Schedules come from the redeployed Stack.

Alarm entries live under `<app>/v1/alarms/organism-migrate/`. No Node lease is
created for this synthetic identity: stock workerd finds its entries through
the orphan scan and adopts them without opening the actors first. The Bucket
lease fences cooperative organismd writers, not workerd Nodes or out-of-band
writers. Keep those stopped throughout offline import and verify.

Bundled KV maps celld's authenticated shard `namespace/0` to workerd's
`organism:kv` actor for `namespace`. Values, metadata, and absolute expiration
milliseconds are preserved. Values over 64 KiB are written create-only to
`<app>/v1/services/kv/blobs/` and verified before their snapshot is installed.
Identical values in different rows get distinct immutable workerd blobs.
Legacy KV alarms only reclaimed space; they are not migrated. The target
hides expired rows at read time even before a workerd maintenance alarm.
Unreferenced legacy objects are left in place.

Bundled D1 moves the authenticated celld database identity to its named actor
under `organism:d1`. Keep the same identity in the target binding (`database_id`
in the usual case). The SQL database is converted in place: tables, rowids,
indexes, constraints, and the migration ledger (including a custom
`migrations_table`) are retained. Celld's LTX operational tables are not copied.
A database with no authenticated stored name is refused.

Bundled Queue backlogs move to `<queue>#0` under `organism:queues`. The
converter keeps message IDs, byte bodies, content types, enqueue time, absolute
visibility time, and sequence within that visibility order. It supports text,
JSON, and bytes. For `bytes`, it encodes a workerd serialized `Uint8Array` so
consumers retain celld's bytes value instead of receiving stock workerd's
`ArrayBuffer`. Arbitrary celld `v8` payloads use a different serialization
format and are refused.
Paused queues, in-flight or retried deliveries, purge transitions, and
DLQ/redrive state (including transfer receipts) are refused before taking the
Bucket lease. Broker counters, old lease generations, and celld wakeups are not
carried into workerd. A nonempty shard gets a workerd alarm for its earliest
message visibility time, so stock workerd starts the Queue pump without a
producer request. Empty shards get no alarm.

Bundled Workflows convert only celld's `complete`, `errored`, and `terminated`
ledgers. A missing ledger with residual tasks is refused; an empty cell after
instance deletion or expiry does not get a snapshot. Import authenticates
celld's `<workflow>/<instance-id>` name under its legacy Worker namespace,
then derives the target actor from the **unchanged public instance ID** under
`miniflare-workflows-<workflow>`. Keep that Workflow name in the target App
Config. Populated legacy Workflows of the same name on different Workers
cannot share this target namespace and are refused.

Workflow conversion needs Node.js 24 on `PATH` for its V8 wire-v15 codec. The
converter runs the codec locally with no Bucket credentials. Params, output,
errors, retained step values and errors, and event payloads keep their
structured-clone types rather than passing through JSON. The 64 MiB codec
input limit is per Workflow cell. Workerd gets a terminal instance and
ordered subscription summaries from celld's step ledger, not an invented
attempt/status timeline: celld does not retain per-step wall times or exact
attempt history on settled steps. The summaries use the recorded terminal
time; the original creation, terminal, event, and expiry times are preserved.
If a legacy step consumed an occurrence without recording its kind, a later
same-name step creates a gap. These ledgers are refused rather than assigning
cached results to potentially wrong replay slots. Sleep-start events are
omitted because celld does not retain the original duration.
The legacy retention alarm is not copied. Workerd enforces expiry and arms
retention on access; idle terminal instances are not proactively cleaned up
by this import alone. No live celld task is restarted by the import.

## Offline R2 copy

For R2 publication, add `--r2-seaweedfs-single-gateway` to `import` **only**
after verifying that the endpoint routes every request to one SeaweedFS 4.53
S3 gateway. A provider that ignores the destination `If-None-Match: *`, or
other writers bypassing the enforced endpoint and lock, invalidate the
no-overwrite guarantee. No generic S3 fallback is attempted. Stop all App
and out-of-band writers; the daemon lease fences cooperative writers only.

Copy uses the legacy source ETag and a create-only destination at
`<app>/buckets/<bucket_name>/<decoded-key>`. It translates the five HTTP
headers and legacy envelope into the ADR 0024 `x-amz-meta-r2` format and
checks the body, ETag, and metadata of the resulting object. Matching copies
are reused; a conflicting or ambiguous destination is never replaced. Source
objects and the proxy's private `<app>/r2-multipart/` receipts are left alone.
The copy path supports unversioned objects of at most 5 GiB whose ETag matches
content MD5 (server-side CopyObject) or has the multipart shape `<md5>-<n>`.
A multipart source is streamed into one create-only PUT guarded by the source
ETag and Content-MD5, so its destination ETag is the body MD5 while the
envelope `version` keeps the original multipart ETag; verify compares the
body SHA-256 and that MD5 ETag. Versioned sources, non-Standard storage
classes, and checksums other than MD5 are not convertible in this slice. `verify`
needs no gateway opt-in because it does not write.

## Registry handoff

Only after verifying the data under the Bucket lease does `import` create
`_organism/celld-backup/apps/<app>.json` with `If-None-Match: *`. That object
is the original Registry body's exact bytes, including formatting. The copy
must match the checked Export's `registry_sha256` and the live legacy bytes.
It is never overwritten, even for a different incarnation of the same name.
An existing conflicting backup, an unreadable or missing live record, an
interrupted legacy Commit, and an unrelated workerd record are not eligible
for replacement. Use an S3 backend which enforces both create and update
preconditions on PUT.

The final write replaces `_organism/apps/<app>.json` with `If-Match` using
its checked legacy ETag, not a newly discovered predecessor. The stub keeps
the App name, ownership/Stack management, resource settings, incarnation,
generation and port, and any already assigned class keys. It drops celld
runtime environment, exposure and deployment metadata. It has `runtime:
workerd` but no `version`, `deployed`, or in-flight intent. The deterministic
nonce identifies the checked manifest for exact read-back settlement; it is
not a workerd Version. A completed retry must see both the exact stub and
matching immutable backup. A successful `import` or `verify` prints the
keys, SHA-256 digests and storage versions to retain with the Export.

The legacy layouts and Artifacts stay untouched. Stage workerd deployment
inputs from the settled Stack, not by replaying old Registry intents. Neither
Artifact publication nor Stack redeploy is part of this tool. Do not use it
to cut over an actual App yet.

## Offline Registry rollback (never-deployed Apps only)

`rollback` takes the same Export, independent manifest SHA-256, Bucket, App
and hosting Worker arguments as `verify`. By default it only previews; it
does not take the Bucket lease or write to the Bucket. Apply by adding both
`--confirm` and `--stopped-and-sealed`, with the daemon's matching
`--lease-ttl-seconds`. Keep organismd, both runtimes and every direct writer
stopped from verification through completion. The flag is an operator
attestation, not a process probe; the tool checks celld logs (sealed or absent), expired
celld Node leases and the offline workerd layout. The Bucket lease fences
cooperating daemon writers, not arbitrary S3 clients. Use a backend that
enforces conditional PUT and unversioned Registry objects.

Rollback requires the immutable legacy Registry backup to match the checked
manifest and the live record to match the exact idle workerd stub. It also
verifies legacy data and the imported workerd layout against the Export.
The Export does not authenticate the celld deployment selector, payloads,
or Artifacts. Rollback therefore refuses a legacy Version, Artifact,
Deployment, or any object under the App's legacy `deploy/` Prefix. It does
not roll back previously deployed Apps. A
newer workerd Registry record or visible divergence (including workerd Node
records or R2 multipart receipts) is grounds for refusal, not a new CAS
predecessor. The only App mutation is one conditional PUT of the legacy
Registry body, using the verified stub's ETag and a fresh nonce in the
restored body to avoid reviving the legacy ETag. Readback confirms the write;
a verified retry of the same restore is a no-op on the Registry. Keep the
runtimes stopped after failure; inspect again after any held lease expires
plus skew. Failure can mean the restore write reached the Bucket but could
not be verified.

This restores the celld Registry and keeps the pre-cutover data in place. It
never deletes a key, restores an Artifact, rewinds Stack state, or replays
workerd writes into celld. **Rollback eligibility ends at the first workerd
launch attempt for the App, even if no Version becomes visible.** Verification
can detect divergence, not prove that workerd never ran or undo events it sent
outside the Bucket. Restarting a legacy daemon and
recovering after activation require a separate operational decision. Retain
the Export, backup and both layouts. The restored record is not an accepted
predecessor for re-importing the original Export.

## Offline prune preview (no apply)

`prune` takes the same arguments as `verify`, plus `--allowlist-sha256`.
It reports exact celld LTX segment keys only. Keep organismd, both runtimes,
and direct writers stopped and the celld logs sealed or absent. The preview checks
expired celld Node leases, the destination data, the exact idle Registry
stub, and the original Registry backup authenticated by the Export. It does
not cover an App after its first workerd Commit. The preview takes no Bucket
lease and issues no Bucket writes.

The Export alone is not a raw archive. Before previewing, retain a separately
reviewed capture of the exact source and originals from the stopped App,
bound to that Export. Do not use a fresh LIST of an already changed or
partially removed layout to replace the capture. Put these files in the
private Export directory as singly linked 0600 regular files:

- `prune.json`: format `1`, with `endpoint`, `bucket`, `region`, `app`,
  `manifest_sha256` (the pinned Export manifest SHA-256), and `objects`.
  `objects` lists **all** canonical legacy `<app>/cells/<cell>/ltx/e<epoch>/<level>/<file>.ltx`
  keys, including historical segments. Each entry has `key`, `sha256` (of
  the raw body), `size` (bytes), `etag` (including quotes), `last_modified`
  (RFC 3339, UTC `+00:00`), and `content_type` and `litestream_timestamp`
  (strings or null). Pin the exact allowlist bytes independently and pass
  their SHA-256 as `--allowlist-sha256`.
- `prune-00000000.ltx`, `prune-00000001.ltx`, …: exact raw bodies in allowlist
  order. The preview matches both backup and live bytes to the approved hash
  and checks the live ETag, timestamp, version, size and supported metadata.
  Only ordinary unversioned objects with a single-part-shaped ETag and
  Standard storage are supported. Preserve `Content-Type` and the
  `litestream-timestamp` user metadata when restoring; tags, ACLs and other
  provider-specific state are outside this preview's recovery scope.

A successful preview prints the exact keys and the plan SHA-256. A missing
checked key is reported as a partial inventory, not skipped or treated as a
completed prune. Preserve the originals and investigate; no new plan is
issued for the remaining keys. The preview does not authorize deleting Node
leases/logs, ownership or retirement records, legacy KV or R2, deploy data,
Artifacts, backups, workerd objects, or unrelated keys.

`--confirm <plan SHA-256> --stopped-and-sealed` rechecks the same plan but
**always refuses to apply**, even when confirmation matches. SeaweedFS 4.53
single-key `If-Match` rejected a changed ETag on the disposable test gateway
but deleted a replacement with the same body ETag and new metadata. The
Bucket lease is cooperative and cannot make that request generation-
conditional or fence a request already delivered to storage. Do not use a
manual DELETE, recursive Prefix removal, or batch delete as a fallback.

## Disposable fixtures

The tool writes stored data in layout 1, which organismd converts when it first starts the App. These fixtures read it back with the last workerd that reads layout 1.

With `capnp`, pinned celld v0.6.3 and SeaweedFS on `PATH`, and `ORGANISM_MIGRATE_TEST_WORKERD` naming workerd 1.20261201.1 (`$ORGANISM_TEST_PREVIOUS_WORKERD/workerd` in the devenv shell), run:

```sh
cargo test --locked --manifest-path tools/organism-migrate/Cargo.toml --test export -- --ignored --test-threads=1
```

`ORGANISM_MIGRATE_TEST_CELLD`, `ORGANISM_MIGRATE_TEST_WORKERD`, and
`ORGANISM_TEST_WEED` can name the binaries explicitly. Set
`ORGANISM_MIGRATE_TEST_ORGANISMCTL` to the absolute path of the production
binary to also verify that the daemon reads the migrated App as idle (this
check needs the pinned celld and workerd on `PATH`). The test creates its own
loopback SeaweedFS and celld and workerd Nodes, uses synthetic credentials
and private scratch directories, and refuses to start on occupied ports. It
does not connect to an existing S3 service. The prune fixture uses `curl`
with SigV4 support to exercise the backend on one synthetic key, restores
that key from checked raw bytes and metadata, and verifies the migrated App
again. The CLI itself never sends a DELETE.
