# organism-migrate

This standalone workspace is for the celld-to-workerd cutover, not part of the
`organismctl` distribution. **This increment implements only read-only
`export`; it is not a complete cutover tool.** It makes no Bucket or Registry
writes, and has no import, verify, rollback, or prune subcommands.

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

## Disposable fixture

With pinned celld v0.6.3 and SeaweedFS on `PATH`, run:

```sh
cargo test --locked --manifest-path tools/organism-migrate/Cargo.toml --test export -- --ignored
```

`ORGANISM_MIGRATE_TEST_CELLD` and `ORGANISM_TEST_WEED` can name the binaries
explicitly. The test creates its own loopback SeaweedFS and two celld Nodes,
uses synthetic credentials and a private scratch directory, and refuses to
start on occupied ports. It does not connect to an existing S3 service.
