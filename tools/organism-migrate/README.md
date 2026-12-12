# organism-migrate

This standalone workspace is for the celld-to-workerd cutover, not part of the
`organismctl` distribution. **This is not a complete cutover tool.** It exports
legacy App data and can install and verify supported Durable Object snapshots.
It does not change Registry records or enable an App.

## Export

Use a stopped Organism and a stopped celld fleet. This increment reads one App
whose Prefix and prior Registry record share a Bucket. All celld Nodes found
for that App must have sealed folded logs and expired leases; this also
refuses a fleet with no sealed log evidence, such as a solo bucket-only Node.
Restore plans from the initial inventory and reads each LTX object at its
recorded ETag. Export checks the App Prefix and Registry again before
publishing. Those checks do not replace stopping the daemon and Nodes.

Use the standard AWS credential environment variables (not command-line
credentials) with an explicit S3 endpoint. Run `organism-migrate export --help`
for the arguments. HTTP is accepted only on IPv4 loopback for the disposable
fixture. The destination must be a new directory in a trusted parent. Its
mode is 0700; the SQLite files and manifest are 0600. Keep the entire Export
and any interrupted staging directory out of Git and logs. The command does
not write a logical plaintext dump to disk.

`manifest.json` is published last and is required to accept an Export. Its
version-1 entries identify the celld cell and local SQLite file and record
per-table row counts, the exact SQLite byte digest, and the logical SHA-256
digest. The logical digest covers the SQLite schema, user/application version,
and typed, length-framed values in binary order within each table, including
SQL-addressable rowids. The Registry digest covers the original bytes without
storing the Registry body locally. A partial publication without a manifest is not usable.

Export refuses facets, legacy TEXT values in celld's storage KV (reporting the
count, not the values), blob-backed KV, App R2 objects (no external data
capture yet), and nonempty Workflow ledgers (no terminal-status decoder yet).
Unsupported data is not silently omitted. Pending alarms are preserved in the SQLite images; no
workerd alarm index is written in this increment.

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
checksums. Since v1 does not contain an inventory digest, it also restores
from the current sealed legacy inventory and compares every cell before
acquiring the Bucket lease. The staged copies are private. The manifest
limit is 16 MiB and the input image limit is 256 MiB per cell.

`import` takes the daemon's `_organism/lease.json` lease (`--lease-ttl-seconds`
must match its configuration, default 30) and uses its renewal and fence.
It uploads and reads back a gzipped workerd snapshot, then creates
`own.json` for an opened, unowned epoch under `<app>/v1/do/<namespace>/<actor>/`. Both PUTs are create-only. A matching
snapshot is reused after an interruption; an existing different snapshot or
owner is refused, never replaced. A failed import may leave a snapshot and
may leave the lease active until expiry. Do not start an App on partial
results. `verify` is read-only and requires both the original legacy source
and the exact offline destination state; verify before starting workerd,
which advances ownership and can change the destination.

The converter keeps user SQL and opaque KV blobs, changing only the internal
storage schema. It validates stored actor names against the preserved IDs;
workerd derives the name from `idFromName` rather than a SQLite metadata row. It refuses pending alarms/wakes, facets, bundled classes
(including Workflows) and unsupported encodings. R2, bundled services, alarm
adoption, Registry transformation, rollback and prune are not implemented.

## Disposable fixture

With `capnp`, pinned celld v0.6.3, workerd 1.20261117.1 and SeaweedFS on `PATH`, run:

```sh
cargo test --locked --manifest-path tools/organism-migrate/Cargo.toml --test export -- --ignored
```

`ORGANISM_MIGRATE_TEST_CELLD`, `ORGANISM_MIGRATE_TEST_WORKERD`, and
`ORGANISM_TEST_WEED` can name the binaries explicitly. The test creates its own
loopback SeaweedFS and celld and workerd Nodes, uses synthetic credentials
and private scratch directories, and refuses to start on occupied ports. It
does not connect to an existing S3 service.
