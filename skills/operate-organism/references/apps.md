# Apps and their data

## Manage an existing App

Use the App's name from `organismctl status`:

```sh
organismctl app show APP_NAME          # settings, Instance, ownership, and cleanup state
organismctl app show APP_NAME --json   # full API response, including Instance environment values
organismctl app config APP_NAME        # committed configuration, Version, and Artifact as JSON
organismctl app errors APP_NAME        # errors by type and cleaned messages; --range 24h|7d|30d, --json
organismctl app update APP_NAME --memory-mb 512
organismctl app update APP_NAME --protect on   # refuse to delete the App until turned off
organismctl app update APP_NAME --storage-warn-at-mb 1024  # warn above this; none removes
```

Updates leave unspecified fields unchanged. Limits apply to the App's Instance; `--memory-mb auto` clears the explicit limit and restores automatic budget sharing. The App `env` is a whole-field replacement: repeat `--env KEY=VALUE` for every variable to keep. On workerd it is compatibility metadata stored with the App, not Worker bindings or process environment ([ADR 0027](https://github.com/wyattjoh/organismd/blob/main/docs/adr/0027-commit-rolls-the-app-config.md#managed-app-settings)). `--clear-env` removes all of it. `show` and `update` print a summary by default (environment keys only), or the API response with `--json`. `config` prints pretty JSON by default, or compact JSON with `--json`. For an App of several Workers, `config` shows only the Worker deployed last; `app show --json` lists every Worker of its last Commit under `workers` (`role`, `script`, `artifact`), and `GET /apps/{name}/workers` adds each Worker's committed config.

A change to an App's memory or `env` **Rolls** it without stopping it, as does every Commit: workerd reads its config only at startup ([ADR 0023](https://github.com/wyattjoh/organismd/blob/main/docs/adr/0023-stock-workerd-in-cluster-mode.md)), so an Instance of the next generation starts beside the old one in the other Slot, with its own data directory and port and the App's full memory share, so the host briefly runs over its memory budget. Once the new Instance is ready (it announces every listener and answers `/ready`), the change is recorded with the new Instance's generation and port in one Registry write, the Tailscale Service moves to the new port, and the old Instance gets SIGTERM, hands its Durable Objects over, and its data directory is deleted. Requests keep reaching the old Instance until then; one that arrives just as Serve switches over can get a 503, and an external ingress must follow the App's new `port`. An Instance killed without SIGTERM leaves its objects unavailable until its 20-second ownership lease expires. A new Instance that doesn't become ready within `rollTimeoutSeconds` (default 120) is stopped, the change is not applied, and the old Instance keeps serving its configuration, also across a crash or daemon restart. The update then fails, saying so, and status reports the failed Roll under the App's `roll` (`state: "failed"`) until a later change Rolls the App or returns it to the configuration its Instance runs. While a Roll runs, status lists both Instances and reports `roll` with `state: "rolling"` and `overcommitMb`, the memory the two Instances hold over the budget.

```sh
organismctl app update APP_NAME --env RUST_LOG=warn
organismctl app update APP_NAME --memory-mb auto --clear-env
organismctl app rotate-storage-credentials APP_NAME  # new storage key swapped in place, old one revoked
organismctl app delete APP_NAME        # type the exact App name to confirm
organismctl app delete APP_NAME --yes  # explicit confirmation for automation
```

**Each workerd Instance has a hard memory Ceiling.** From `budget.memoryMb`, subtract Apps with explicit `memoryMb` and divide the rest evenly among the other Apps. Each Instance receives its Ceiling at launch. Changing or clearing a committed App’s `memoryMb` Rolls it onto the new Ceiling; other Apps take their new shares the next time they start. During a Roll, the candidate gets its full Ceiling beside its predecessor. The kernel can OOM-kill an Instance that exceeds its cap; organismd logs `oom` and retries the acknowledged Commit after the normal crash backoff.

**A Ceiling below 2048 MB also makes V8 collect garbage sooner**, so steady traffic doesn't push a small App over it. organismd starts the Instance with `--max-semi-space-size` (1 MiB for each 128 MB of Ceiling, rounded down to a power of two, at least 1) and `--initial-old-space-size` (four times that). Neither limits the heap: an App whose live memory passes its Ceiling is still killed, and needs a larger `memoryMb`. With the flags, the error of a failed start may also quote a workerd warning that its bootstrap compile cache failed its compatibility check. That isn't the cause: workerd compiles those scripts from source instead. `limits.mode` `none` sets neither.

**An Instance may open as many files as organismd's hard limit allows.** workerd holds about five files for each Durable Object class while it starts, so an App with 256 classes needs about 1,300, more than the usual soft limit of 1,024. organismd raises each Instance's soft limit to the hard limit it was started with (on macOS to at most 10,240) and leaves its own limits alone. It never raises the hard limit: if that is under 2,048, a failed start names it, and you raise it yourself, with `LimitNOFILE` under systemd or `ulimit -Hn` in a shell.

**An Instance that stops answering is killed and restarted.** Open-source workerd enforces no CPU limit, so one request that never yields (an endless loop) holds the Instance's only thread and every other request waits behind it. organismd probes each Instance's `GET /ready` every second; once a serving Instance has failed every probe for `unreadyRestartSeconds` (top level of the config, default 30; workerd itself exits after about 60 s without progress, so a higher value gives a blocked Instance no more time), organismd SIGKILLs it with no drain, logs it, reports `unready` as its last exit, and restarts it after the normal crash backoff, counted in `restarts`. The requests it held fail. An Instance that is starting, being Rolled in or running D1 migrations is not affected. One that is merely busy for longer than the setting is killed too, so raise it for Apps that do long synchronous work or run long D1 queries ([ADR 0030](https://github.com/wyattjoh/organismd/blob/main/docs/adr/0030-restart-unready-instances.md)).

**To restart one App by hand, change its memory limit**, which Rolls it onto a new Instance with the same Version, even while the old one hangs (it is killed after 10 s):

```sh
organismctl app show APP_NAME                     # note the current limit
organismctl app update APP_NAME --memory-mb 513   # any value other than the current one
organismctl app update APP_NAME --memory-mb 512   # optional: put it back, which Rolls it again
```

A change of `env` alone, or a deploy that changes nothing, does not start a new process. A deploy onto a hung App works; with D1 migrations it takes about 35 s longer, while the leases of the killed Instance lapse.

`limits.mode` defaults to `cgroup` and requires a delegated Linux cgroup v2 memory subtree. Use `limits.mode: "none"` for local development without enforcement (including on macOS); startup warns and `/status` reports the selected mode. `limits.maxRequestBodyBytes` caps request bodies at the router (default and maximum 1 GiB): a larger declared `Content-Length` gets 413 before the Worker starts, and a body without one is streamed and cut off at the limit, so the Worker's read of it fails. That failure does not survive a forward: if the Worker passes such a body on with `fetch(request)`, to a Durable Object or another Worker, the callee reads a body that was cut off (over the limit, or by a client that left) as a complete one. Where that matters, require a `Content-Length`, pass the stream over RPC, or read the body before forwarding it. A `GET` or `HEAD` body without a `Content-Length` is capped at 64 KiB. Remove the retired `budget.placementWeight` and App/Worker `placementWeight` settings before upgrading; the retired `celld` and `containers` config sections are refused (see [Run an Organism](daemon.md)).

**A backup of an App's data, D1 included, is a copy of the App's whole Prefix.** There is no backup command, so back up an App's KV, D1, Queue, R2 and Durable Object data by copying every object under its Prefix, and restore the Prefix whole. The Prefix doesn't hold the App's Registry record, sealed secrets or Artifacts, which live under `_organism/`. Never put a lifecycle or expiry rule on an App's Prefix, beyond aborting incomplete multipart uploads: workerd's cluster mode keeps its ownership and lease records there.

**A protected App can't be deleted.** With `protect` on (`--protect on`, `"protect": true` on `POST /apps` or `PATCH /apps/{name}`), every delete answers 409, changes nothing and names `organismctl app update APP_NAME --protect off`, whoever asks, `alchemy destroy` included. It guards against accidents only: whoever may change the App may turn it off. It never Rolls the App, and a delete already begun finishes, also after a restart. The App's view, `show` and `status` report it. Its record holds the field only while on, and an organismd without the setting neither runs nor lists such an App, so turn it off before a downgrade. `GET /status` advertises it as `workerdProtect`.

**Deleting an App permanently removes its entire Prefix and persistent data, not just its running Instances. There is no keep-data mode.** Without `--yes`, deletion requires terminal input and an exact-name confirmation. The command displays the managing Stack/stage when known and reports success only after the API confirms cleanup is complete. A failed or timed-out DELETE can still have started irreversible deletion: organismctl checks the App once, reports pending cleanup and retry timing when available, and exits unsuccessfully without sending another DELETE. Check `app show` or `status` for subsequent progress.

All App commands accept `--socket PATH` (or `ORGANISM_SOCKET`) and `--timeout-seconds N` before or after the App subcommand. Each API request has a 60-second deadline by default; confirmation time is excluded, and a deletion failure's follow-up state check is capped at five seconds. Increase the deadline for a slow Roll or large Prefix cleanup: a Roll can take up to `rollTimeoutSeconds` (120 s by default), and organismd finishes it even if `app update` gives up waiting, so check `organismctl app show` for its `roll`.

Operator updates and deletion do not edit Alchemy state. For an App managed by Alchemy, change or destroy its Stack for lasting desired-state changes.

## Storage use

Each App's view (`GET /apps/{name}`, `GET /status`) has `storageUse`, `{"bytes", "measuredAt"}` (`measuredAt` in Unix ms), which `organismctl status`, `app show` and the console show. `bytes` is the sum of the sizes of the objects under the App's Prefix, in the bucket the App lives in (the Organism's, or its own in `bucketPerApp`). The Registry record, deploy history, sealed secrets, metrics and Artifacts, all under `_organism/`, don't count.

organismd measures one App at a time, each about once an hour, the Apps' turns spread over it. The field is absent (`unknown` in the CLI) until the App's first turn, which comes within about five minutes of its creation (in `bucketPerApp`, of its first Commit, which makes its bucket) or of organismd's start (still one App at a time, so slow listings delay it). A failed first turn is repeated after about five minutes. Each following turn comes about hourly (the second may come sooner than an hour after the first). No figure is stored, so a restart starts every App unknown. A measurement that fails is logged and leaves the last figure, as does one still under way, which also holds back the other Apps' turns; a page of a listing that takes 30 s fails it. A deleted App's figure goes with it.

**Storage warning.** `storageWarnAtMb` (`--storage-warn-at-mb MB|none`, on `POST /apps` or `PATCH /apps/{name}`, where `null` removes it) is a whole number of MB in `memoryMb`'s unit (1048576 bytes); 0 is refused. While the last measured `bytes` are above it, the App's view has `storageWarning: true`, and `status`, `app show` and the console warn. The warning is derived when the view is built, never stored, so an unmeasured App has none, also after a restart until its first turn. It blocks nothing and never Rolls the App. The Registry record holds the field only while set, and an organismd without the setting neither runs nor lists such an App, so remove it before a downgrade. `GET /status` advertises it as `workerdStorageWarning`.

## Deploy history

`GET /apps/{name}/deploys` answers `{"app", "deploys": [...]}`, newest first, at most 50, `[]` when there are none and 404 for an unknown App. Admin and observer tokens read any App's; a deploy token only an App its Scope reaches. There is no `organismctl` command; the console's Deploys page shows each entry's time, Version, stage, changed Workers and commit, linked only when the repository is an `https` address without credentials.

Each entry has `time` (Unix ms at acknowledgment), `generation`, `version`, `stack` and `stage` when the App has them, `workers` (`script`, `role`, `artifact`), `changed` (scripts added, removed or with another Artifact), `recovered` (only when true) and `source` (`{"commit", "repository"?}`, when the deploy named one; never on a recovered entry). It holds no var, Access data or secret. A Commit identical to the previous one (Workers, exposure, Access, vars, default script, App settings, secret values) adds nothing, and neither do settings changes or restarts. An App's view carries `lastDeployGeneration`, the newest entry organismd knows is written.

The history is written after the Commit, without delaying it, and retried while the bucket refuses. If organismd stops first, the next start adds the current Commit with `recovered: true` when its Artifacts differ from the newest entry's; other lost entries stay lost ([ADR 0031](https://github.com/wyattjoh/organismd/blob/main/docs/adr/0031-deploy-history.md)). It is stored at `_organism/deploys/<app>.json` and deleted with the App. A 500 naming a newer format means a newer organismd wrote it: upgrade. organismd never overwrites a document it can't read.

## Request metrics

`GET /apps/{name}/metrics?range=24h&worker=<script>` counts an App's invocations by Worker and Version: with `range` `24h` (the default) by minute over the last 24 hours, with `7d` or `30d` by hour (`stepSeconds` 3600). Figures are kept from `since` (Unix ms) to `end`, so time after it without a point was idle, and only time before it is missing; it is null when nothing is kept. `"unrecorded": true` says the running Instance has no export socket (a new deploy tries again), and `"complete": false` that stored figures of the range are missing: still loading, or, with `"leftOut": true`, left out by the memory limit (`24h` only) or a newer format. A reply too large for all its hours starts `since` at the oldest it holds. Both parameters are optional; another `range` or an unknown parameter is 400, an unknown App or Worker 404. Admin and observer tokens read any App's; a deploy token only an App its Scope reaches. `organismctl app errors APP_NAME` prints their errors; the console's Metrics page graphs them, refreshed about once a minute, and reads no reply over 8 MiB. Two reads are answered at once, one for each API token (the Unix socket's callers count as one); a read waits up to 10 s for its turn and is then refused with 503 and `Retry-After`. A reply has 30 s to be read, after which it is cut short of its `Content-Length`.

**Recording costs a busy App CPU, latency, throughput and memory** ([figures](https://organismd.dev/docs/observability.md#request-metrics)). It is on by default; an App near its memory limit, or serving very many small requests, may want it off with `organismctl app update APP_NAME --record-requests off`, or `organism: { recordRequests: false }` in its stack. That Rolls the App, and the route then answers `"recording": false` with what was counted before. The next deploy that changes the App puts back what the stack declares (on when it declares nothing), so after the command set it in the stack too. An organismd older than the setting skips the record of an App that turned it off: the App is not run or listed (404) and a create under its name fails (500), though its data stays. Turn recording back on for every such App before rolling organismd back.

Each point has `count`, `errors` (outcome not `ok`, or a 5xx), `triggers`, `statuses` and a duration histogram: bucket `i` holds durations in (2^(i/8), 2^((i+1)/8)] microseconds. Stored are those numbers, the minute, the Worker and Version, and the drops, never a URL, header, body or stack trace. `errors` lists the App's errors by type (`types`: `{type, count}`), whatever `worker` names: the exception's name when it looks like an error class, else `other`; else workerd's outcome; else `HTTP 5xx`. Admins (the Unix socket and admin tokens) also get `messages` (`{type, message, count}`); for observers and deploy tokens the key is absent. **Messages are cleaned on a best-effort basis**: quoted text, URLs, emails, paths, numbers and identifiers are replaced, but a bare word (`no such user bob`), a host name without a scheme, the middle words of a path with spaces or a short all-letter secret stays. Each hour keeps 20 types and 50 messages (rest `other`), each message at most 120 characters, for as long as the counts (up to 31 days), removed with the App. `instances` has each Instance's CPU (percent of one core) and memory (bytes) per minute (per hour for `7d` and `30d`) as `mean` and `max`, whatever `worker` names and whether or not requests are recorded; the two Instances of a Roll stay apart, at most 16 an hour are kept, and under `limits.mode` `none` it is empty, not zero. The last 24 hours are in organismd's memory and in `_organism/metrics/<app>/` in its bucket: at most 25 hourly and 31 daily objects, saved about every 5 minutes and, within 5 s, on a clean stop, so a crash loses at most about 5 minutes. A start loads them in the background. Deleting the App removes them. A failing bucket delays no request or deploy; organismd logs `could not save App <app>'s metrics; retrying` and catches up. `<path> of App <app>'s metrics is of a newer format` means a newer organismd wrote that object: it is left as it is, and what it holds is missing until organismd is upgraded. Counts are exact only below saturation, since workerd drops spans when its export queue is full (`dropped.exporter`); `dropped.batches` counts batches organismd did not count ([ADR 0036](https://github.com/wyattjoh/organismd/blob/main/docs/adr/0036-request-metrics-from-workerd-spans.md)).

## Work with an App's data

Use `organismctl d1`, `organismctl kv`, and `organismctl r2`, and `organismctl do` to [export](#export-a-classs-durable-objects) and [import](#import-a-classs-durable-objects) Durable Objects; [`organismctl cloudflare export`](#export-durable-objects-from-a-cloudflare-worker) copies them out of Cloudflare. `kv` and `r2` run on the daemon host and connect to organismd's management socket (`--socket` or `ORGANISM_SOCKET`), not to the App's public URL.

`d1` and `do` also reach a remote Organism over its TCP API (`api.listen`), with `ORGANISM_URL` (`http` or `https`, a base path allowed, no user name, password, query or fragment) and `ORGANISM_API_TOKEN`, an admin token or a deploy token with `operator` whose Scope reaches the App. The target is the first of `--socket`, `ORGANISM_URL`, `ORGANISM_SOCKET`, the default socket; `ORGANISM_URL` with `ORGANISM_SOCKET` and no `--socket` is an error, as is a URL without a token, and an empty variable counts as unset. They print the target to stderr (`--json` on stdout is unaffected), follow no redirect, use no proxy, and never retry: a `d1` request that fails after it was sent may have run its SQL. The client machine needs a system CA bundle (or `SSL_CERT_FILE`), for an `http` URL too.

Use the deployed database identity, KV namespace ID (the binding name if the Artifact has no `id`), or R2 bucket name. The same names in another App refer to different storage.

```sh
organismctl d1 shop execute orders --command 'select count(*) from orders'
organismctl kv shop put cache images/logo --file logo.png
organismctl kv shop get cache images/logo > logo.png
organismctl kv shop list cache --prefix images/
printf '%s' '{"keys":["old-a","old-b"]}' | organismctl kv shop bulk delete cache
organismctl r2 shop put photos images/original --file original.jpg --content-type image/jpeg
organismctl r2 shop head photos images/original
organismctl r2 shop get photos images/original > original.jpg
printf '%s' '{"keys":["old-a","old-b"]}' | organismctl r2 shop multi-delete photos
```

`put` reads an inline value, `--file PATH`, or stdin when neither is given. `get` writes raw bytes to stdout. Bulk commands read JSON from `--file PATH` or stdin. `--timeout-seconds` defaults to 60 for CLI requests, and to 600 for each request of `d1 … import`. It is only how long the command waits: organismd ends a D1 request after `rollTimeoutSeconds` (120 by default) and stops the Instance, which restarts, since the SQL may still run.

### Import a Cloudflare D1 export

```sh
npx wrangler d1 export orders --remote --output orders.sql
organismctl d1 shop import orders orders.sql --check
organismctl d1 shop import orders orders.sql
```

[The website](https://organismd.dev/docs/d1#move-a-database-from-cloudflare) has the whole cutover. Stop writes before the export: rows written to Cloudflare after it are not in the dump, and whatever the App writes before the import ends is lost. There is no undo, so keep the source database and the dump. Get the user's approval before `--replace`, `--drop-missing` or `--force`.

- **What it does.** It checks the dump in a private temporary database, loads the rows into temporary tables beside the live ones while the App serves, and puts them in place with one transaction (the swap), during which the App's queries wait. Afterwards the database holds the dump's tables, indexes, triggers and views, and no others. The machine that runs it needs memory and temporary disk space of a little more than the dump's size.
- **Refusals**, named together, except for what ends the check at once: SQL that can't be loaded, such as a virtual table, a table or view of the dump named `pragma_*` or `json_each`, one of the database named `pragma_table_list`, `pragma_table_info` or `pragma_foreign_key_list`, and an App without a running Instance. `--replace`: the database holds rows. `--drop-missing`: it has tables that the dump lacks, empty ones too; if any table holds rows, `--replace` is needed as well. `--assume-migrated`: the dump has no known migration history and the App has applied migrations; the dump's schema must include every one of them, and the App keeps its own history. `--force`: the dump seems too large for the App's Ceiling; it passes no other check. No flag passes a dump without rows, one that lacks a migration the App has applied, virtual tables, what is over D1's limits, rows that reference each other in a loop (set one reference to NULL before the export; a row may reference itself), or rows that reference each other in a chain of more than 10 through `ON DELETE CASCADE` columns that an import can't clear (`NOT NULL` ones, unless a single column references its own table and is in no unique index), since D1 could not delete them again. Migration histories don't count as rows.
- **`--check`** writes nothing to the database, prints each table's rows on both sides with every refusal and warning, and exits with 0 if an import with the same flags would go ahead, else 1.
- **Exit codes.** 0: imported. 1: failed, or the outcome is unclear. 130 (Ctrl-C), 143 (SIGTERM) or 129 (SIGHUP, when its terminal closes; ignored under `nohup`): a signal stopped it, whatever the outcome. Read the error for 1, 129, 130 and 143 alike: it says whether the live data is unchanged, whether the import took effect but its row counts differ or could not be compared, or that the outcome is not clear, in which case check the data before importing again. A stop before the swap leaves the live data unchanged, and tries for up to 10 s to remove the temporary tables. One during the swap waits for the outcome, and exits with 0 if the import succeeds; a second one exits at once, with the outcome unclear.
- **Running it again.** An import that failed or was killed can be run again, and the next one removes what it left. Of two at once one wins, usually the one that began last, and the other fails. An import fails, the live data unchanged, if a deploy migrates the database or its schema changes otherwise before the swap, or if, between its check and its first write, another import's temporary tables change or, without `--replace`, an empty table gets rows: run it again. One that took over from another and failed leaves its marker, the table `_organism_import`, which the next import removes.
- **Migrations.** The App's history becomes the dump's (Alchemy's `__alchemy_migrations`, else the database's own migrations table, else `d1_migrations`), so the next deploy applies only what the imported data lacks.
- **Memory.** The estimate is 128 MB, the database's size, and six times that of its `CREATE INDEX` indexes, which the swap builds in memory. Under `limits.mode` `none` it is not checked. Measured on a 1.2 GB dump (847 MiB as a database, 4.7 million rows, 155 MiB of indexes) with the suggested 1920 MB: no OOM kill; over several runs the load took 54 to 81 s, and the swap 5 to 6 s, or 7 to 10 s with `--replace`. At 1024 MB the Instance was OOM-killed in the swap, the live data unchanged. A Ceiling near the estimate can lengthen the swap: without `CREATE INDEX` indexes the same rows took 0.3 s at 6144 MB and 12 s at 1024 MB, although the estimate for them is only 820 MB; lower limits are untested. For a short pause, set it well above.
- **Large indexes.** 317 MiB of them took a 9 s swap. With 1.3 GiB D1 failed with an internal error after 25 s, the live data unchanged; sizes in between are untested. An App whose Instance fails its readiness probe for `unreadyRestartSeconds` may be restarted, which would end a long swap, and one over `rollTimeoutSeconds` is ended too.
- **Text.** Cloudflare's export may change a text that holds both a line break and a literal `\n`; this is not tested against a real export. Before exporting, look for them in each text column: `SELECT id FROM posts WHERE instr(body, char(10)) AND instr(body, '\n')`.

The management HTTP API exposes these methods below `/apps/{name}`. Percent-encode each resource and key as one path segment, including any `/` inside a key.

| Method | Path | Request / response |
| --- | --- | --- |
| GET, PUT, DELETE | `/kv/{namespace}/keys/{key}` | Raw value bytes for GET/PUT; PUT and DELETE return 204. Optional PUT `CF-KV-Metadata` JSON header and `expiration` or `expiration_ttl` query. |
| GET | `/kv/{namespace}/list` | JSON page; optional `prefix`, `cursor`, `limit`. |
| POST | `/kv/{namespace}/bulk/get` | `{ "keys": ["a"], "type": "text", "withMetadata": false }`; value map, with `null` for missing keys. `type` and `withMetadata` are optional. |
| POST | `/kv/{namespace}/bulk/put` | `{ "entries": [{ "key": "a", "value": "hello" }] }`; optional per-entry `base64`, `metadata`, `expiration`, `expirationTtl`. |
| POST | `/kv/{namespace}/bulk/delete` | `{ "keys": ["a"] }`. |
| GET, HEAD, PUT, DELETE | `/r2/{bucket}/objects/{key}` | GET streams bytes and accepts `Range`; HEAD returns object headers; PUT streams raw bytes and returns JSON metadata; DELETE returns 204. |
| GET | `/r2/{bucket}/list` | JSON page; optional `prefix`, `cursor`, `limit`, `delimiter`, `startAfter`. |
| POST | `/r2/{bucket}/multi-delete` | `{ "keys": ["a"] }` (1–1000 keys); returns 204. |
| POST | `/durable-objects/{class}/export` | No body; optional `worker`. Stops the App and streams the file ([below](#export-a-classs-durable-objects)). |
| POST | `/durable-objects/{class}/import` | The exported file, with a `Content-Length`; optional `worker`, `names`, `skipUnnamed`, `replace`, `check`. Stops the App, unless `check=true` ([below](#import-a-classs-durable-objects)). |
| POST | `/durable-objects/discard` | No body. Gives up an import that failed halfway, and starts the App. |

KV bulk puts and deletes accept 1–1000 entries and try each key independently and return `{"results":[{"key":"a","status":204}]}` in input order, with an `error` on each failed entry. They are not transactions; the CLI prints these results and exits nonzero if any entry fails.

On TCP, a deploy token must have `operator` and reach the App's Scope; observers cannot use these routes. An unbound resource returns 404, a Roll returns 409, and no acknowledged Instance returns 503. `operator.maxBodyBytes` limits management request bodies to 100 MiB by default; the underlying protocols may have smaller limits (for example, 25 MiB per KV value). A D1 reply (query results or the migration list) over 32 MiB of JSON is refused with 400; its statements may already have run. organismd stages an upload whole in an unnamed file in its `TMPDIR` (`/tmp` by default) before it forwards it, so one that is cut short, by its client or by the end of its API token, never reaches the Instance. Leave room there for `operator.maxBodyBytes` for each App uploading at once: an App takes one Operator request at a time. The retired `organismctl celld` and `POST /apps/{name}/celld` are no longer available.

## Export a class's Durable Objects

```sh
organismctl do APP_NAME export CLASS --out rooms.ndjson                   # --worker SCRIPT if several have the class
```

**The App is down for the whole export, until it has started again.** organismd stops it, starts workerd without any of the App's code in its place (the copier), reads every object and starts the App ([ADR 0038](https://github.com/wyattjoh/organismd/blob/main/docs/adr/0038-copier-instance.md)). Callers get 503 meanwhile, and alarms that fall due run afterwards, at their own scheduled time. The command doesn't ask first, so get approval for the outage. Nothing is staged on the host, so a slow connection makes the outage longer: for a large class run it on the host. Progress is on stderr and in `organismctl status`.

**The file holds the App's data unencrypted.** It is created with mode 0600 under its final name only once it is complete and its digest and counts match; an existing file is refused before the App stops. It is JSON lines ([format](https://github.com/wyattjoh/organismd/blob/main/src/objects.rs)): integers, text and blobs as SQLite stores them, key-value data with its types, the alarm, and the object's ID, not the name it was made from. The digests catch damage, not tampering.

| Exit | Meaning |
| --- | --- |
| `0` | The file is complete, and the App runs. |
| `1`, "holds the whole export, but" | The file is complete and kept, but the App isn't running yet. Check `app show`. |
| `1`, "is complete, but storing its name failed" | The file is complete, but a crash of the host now could lose it. |
| `1` otherwise | No file of this export, though the error may name one that was already there. It has the reason and whether the App runs, or says to check `app show`. |

What is refused:

- **Before the App stops:** an unknown class or Worker (404), a class that several Workers have without `--worker`, an App without a Commit, and one that is being Rolled or changed (409).
- **Once it has stopped, naming the object and the table or key:** contentless FTS5 tables and any other virtual table that can't be read back (other FTS5 tables and R-trees can), an FTS5 table whose index differs from its external content, a table whose columns hide the rowid under all three of its names, a key, a name or a statement with an unpaired surrogate (shown as U+FFFD; what truly holds U+FFFD is exported), and key-value data that holds a `Request`, a `Response`, a `Blob` or a stub, can't be read, or has over 32 MiB as text. An object with facets (`ctx.facets`), whose databases only the App's code can reach, or whose log in the bucket can't be read, is refused by its ID before anything is sent; `ctx.facets.delete(name)` removes one with its data. Nothing is skipped. The App starts again. Change or delete what is named through the App, and export again.

An FTS5 table with external content is in the file as its definition, without its index, and the import builds the index from the content. So the export has FTS5 compare the two (`integrity-check` with rank 1), and refuses an index that leaves out rows, holds other text than the content, or can't be compared. If the App can do with an index of every row as stored, have it run `INSERT INTO docs(docs) VALUES ('rebuild')` and export again. Never decide that for the user, since rows left out on purpose become searchable.

The export ends, and the App starts again, when the client goes away (Ctrl-C included) or takes nothing for 60 seconds, its API token is revoked or expires, or the copier fails or sends nothing for 60 seconds. The copier has the App's memory Ceiling: if it is killed on very large values, raise `memoryMb`. An object whose alarm is due and that takes several minutes to read can fail too, since workerd cuts an alarm handler off after 15 minutes. `--timeout-seconds` bounds each wait for organismd, which sends progress every five seconds, not the whole export.

Meanwhile a Commit, a settings change, a credentials rotation, an Operator command and a second export get 409; other Apps are unaffected. Deleting the App ends the export and deletes the App.

- **organismd is stopped:** the export ends without a file, and the next start starts the App.
- **organismd crashes or is killed:** there is no file, and the App's record still marks the copy. The next organismd starts once the Bucket lease has run out (up to about 35 seconds by default), and starts the App once no lease of the copier is valid either, about 24 seconds after the copier's end. While it waits for that, `startError` says that the Instance that copied may still run, and changes and a delete get 409. On macOS a copier can outlive organismd and keep its lease: end that `workerd` process.
- **An older organismd** doesn't start or list an App that is marked like this, and its name can't be created. Its data is safe. Start a release with this command, wait until the App runs, and only then go back.

Over HTTP, `POST /apps/{name}/durable-objects/{class}/export` answers refusals as JSON, and otherwise 200 with `application/x-ndjson`. Lines that start with `{"control":` are not part of the file: `progress`, `error` with its `message`, and last `done` with `started` and, if the App didn't start, `startError`. An answer without `done` was cut off.

## Import a class's Durable Objects

```sh
organismctl do APP_NAME import CLASS rooms.ndjson --check                 # changes nothing, and the App keeps serving
organismctl do APP_NAME import CLASS rooms.ndjson                         # --worker SCRIPT if several have the class
organismctl do APP_NAME discard                                           # gives up an import that failed halfway
```

**The App is down for the whole import, until it has started again.** The command doesn't ask first, so get approval for the outage, and another for `--replace`, whose overwritten data nothing brings back. Run `--check` before either. The App must have a Commit with the class.

What happens, in order:

1. `organismctl` checks the whole file, and the names, before it sends anything.
2. organismd takes the upload into an unnamed file under `dataDir` and checks it again. The App still serves, so a slow connection doesn't make the outage longer.
3. The App stops, and a copier tries every schema and key-value entry in an object of its own, which keeps nothing. An object with facets, or whose log in the bucket can't be read, ends the import by its ID, `--replace` or not; have the App remove them with `ctx.facets.delete(name)`. Without `--replace` it looks whether the target objects hold data. Everything refused up to here is listed (at most 1,000 reasons), nothing was written, and the App starts again.
4. organismd records in the App's record that the import writes, and then writes the objects one after another, each read back and compared.
5. The App starts.

**Who can end it.** Until step 4, Ctrl-C, a lost connection, or a token that ends cancels the import: nothing was written and the App starts again. (A repeat of a failed import that ends before it writes leaves the App stopped, as it was.) **From step 4 on organismd finishes the import and starts the App without the command.** The command says which of the two it is, or that it can't tell, as when the connection is lost; after Ctrl-C it can't rule out that organismd had just begun to write. Then check `app show`. Only a failure of the import, a stop, crash or lost Bucket lease of organismd, or a DELETE of the App ends it then.

| Option | Effect |
| --- | --- |
| `--check` | Uploads and checks the file, reports objects, rows, keys, size, overdue alarms, another compatibility date or flags, and every refusal known while the App serves. Exits with `1` if the import would be refused, and also if objects may hold data and `--replace` isn't given. |
| `--names FILE` | Needed when the class has another `uniqueKey` than the file's (another Worker or class name when it was first deployed), and always for a file from `cloudflare export`. Each object then gets the ID that `idFromName` gives its name in this class. |
| `--skip-unnamed` | With `--names`: leaves out the objects without a name instead of refusing. Objects made with `newUniqueId()` have none, so they can't move to another `uniqueKey`. |
| `--replace` | Empties a target object that holds data, its tables, keys and alarm, before writing it. Objects that the file doesn't hold are never touched. |

**What `--check` can't tell**, since it doesn't stop the App: whether the objects it counts as "may hold data" do (a deleted object leaves files in the bucket), and whether SQLite and workerd accept the file's SQL and values.

**The names file** is UTF-8 with a name on each line, at most 256 MiB. Empty lines are skipped. A line that starts with a double quote is a JSON string, for a name with a newline or a leading quote. A name given twice, or one that no object of the file has, is refused. A name with an unpaired surrogate can't be given with the command.

**Memory.** The copier runs under the App's Ceiling and needs 160 MB and 19 MB for each MiB of the file's largest row or key-value value, at least 256 MB. To that come 72 MB for each MiB of the largest schema and 1 MB for every 16 of its tables, indexes, views and triggers. Less is refused before the App stops, with the `memoryMb` to set. **These figures are too low for a large object, and nothing checks for it**, on an export either. In a rehearsal with rows of 1 MiB the copier used 1.0 to 1.4 GB; at 1024 MB the export of a 755 MB object was OOM-killed (2 of 2) and the import needed a second copier; 2048 MB passed the export. The cause isn't known. For an object of several hundred MB, give the App 2048 MB or more for the copy. An object with an external-content FTS5 table needs 160 MB and 33 MB for each MiB of its rows, and at most 64 MiB of them; that is refused in step 3. Under `limits.mode` `none` only the 64 MiB hold.

**The upload.** organismd takes one at a time (else 503 with `Retry-After`). It may take 10 minutes plus the file's size at 64 KiB/s, is ended (408) once it falls behind that, and may not pause for 30 seconds. The disk of `dataDir` needs twice the file's size and 1 GiB free (else 507).

Other refusals before the App stops: a damaged, cut or unknown file, over 1,000,000 objects, a file from a class with SQLite storage for a class without it, an object that has the key `__organismd_import` (organismd's own mark), and an App that is being Rolled, changed or copied (409).

An alarm keeps its time. One that is overdue, or falls due meanwhile, runs once the App has started. Triggers don't run during the import, but the file's triggers and views are then the App's: import only files you trust.

### An App held after a failed import

**If an import fails from step 4 on, the App stays stopped.** `startError` in `app show` and `status` says `App … stays stopped: an import of its … objects ended after at least … of …` with the reason. organismd's log has it too, but only the command shows the keys or tables it was about. After a crash the next organismd first waits out the copier's leases, as after an export, and changes and a DELETE get 409 until then. The ways out:

- **The same import again:** the same file to the same class, with `--replace` and the names as before. It goes on after the objects recorded as whole; no data has to be confirmed again. Another import gets an error.
- **`organismctl do APP_NAME discard`** empties the object that was half written, keeps the whole ones, clears the mark and starts the App. An object that was to be replaced may be empty, and no replaced data comes back. Importing again afterwards needs `--replace`. If the discard fails or is cut, the App stays held: check `app show` and run it again.
- **Deleting the App**, with all its data.

Never choose between them for the user. Meanwhile a Commit, a settings change, a credentials rotation, an Operator command and an export get 409 with the reason. Only `organismctl app update APP_NAME` with `--memory-mb N`, `--protect on|off` or both is accepted. It starts nothing, and the next import uses the new limit. A protected App needs `--protect off` before it can be deleted.

What can fail only in step 4, and will again: the index of a full-text table over a view or over generated columns, whose size the file doesn't tell; an index over an expression, which can be larger than its table; and a row that only SQLite refuses, mostly in a file changed by hand. workerd cuts off one transaction after about 30 seconds or 1 GiB of changes. Discard such an import.

| Exit | Meaning |
| --- | --- |
| `0` | Every object was imported, and the App runs. |
| `1`, "objects were imported, but" | All objects are whole, but the App isn't running yet. Check `app show`. |
| `1`, "nothing was written" | The import was refused or cancelled. |
| `1`, "organismd cancels the import" | It was interrupted. Check `app show`, in case organismd had just begun to write. |
| `1`, "organismd finishes the import without this command" | It goes on, or was cancelled if organismd had not yet begun to write. Check `app show`. |
| `1`, "it isn't known whether objects were written" | Check `app show`, and run the same import again if the App is held. |
| `1`, "stays stopped" | The App is held. The message has both commands in full. |

**An older organismd**, one without these commands, doesn't start or list an App with such a mark, and its name can't be created. Its data is safe. `layout back` refuses it. Finish or discard the import before going back.

Over HTTP, the import answers refusals known before the upload is whole as JSON, and otherwise 200 with `application/x-ndjson`, control lines only: `progress` (`phase` `writing` comes before the first write, and before organismd records that it writes), `plan`, `refusal` (`reason`, `id`, `name`, `message`), `error`, `imported`, and last `done` with `started` and, if it isn't, `held` or `startError`. With `names=true`, a line `{"control":"name","name":"…"}` for each name comes before the file. The discard answers alike, with `discarded` (`emptied`, `whole`).

## Export Durable Objects from a Cloudflare Worker

```sh
organismctl cloudflare export WORKER CLASS --names names.txt --out rooms.ndjson   # --account ID, --url URL, --yes, --leave-copier-latest
```

**Get the user's approval before running it, with or without `--yes`, and again before passing `--yes`.** It changes a live Worker on Cloudflare: every route and class of it answers 503 until the export ends, its crons are missed, mail to an Email Worker fails, its queues' messages are retried and may use up their retries (have the user pause delivery), and running Workflows may fail. **Nobody may upload or deploy to the Worker while an export runs**, CI, `wrangler`, the dashboard and a second export included: have the user pause those before it starts, and until it has ended and the Worker is checked. Cloudflare has no lock for this, and the command can't always tell another deployment from its own. Writes made after the export are not in the file, so stop them first. A check against Cloudflare on 2027-01-01 showed: the upload is also taken from a Worker on legacy migrations, a token with Workers Scripts: Edit is enough, the data arrived complete, the Worker was restored after Ctrl-C, a 300 MB object was copied, and alarms ran about 20 seconds late. A second check the same day ran the command without a proxy: the upload of the Worker's own code stayed the latest version, the copier's versions were deleted, `wrangler versions secret put`, `wrangler deploy` and a second export worked afterwards, the printed `curl` command restored the Worker after a SIGKILL, a Worker with static assets was refused and `--leave-copier-latest` exported it, and the file was imported. An export after the objects began to check the signature themselves worked too. Not tried there: queues, crons, mail, Workflows, `--url`, split deployments, and somebody else's upload in the middle of an export. Somebody else's deployment during the copy stayed live. Say so.

The token is `CLOUDFLARE_API_TOKEN` (Workers Scripts edit), the account `--account` or `CLOUDFLARE_ACCOUNT_ID`. Keep the token out of the conversation. No organismd takes part. The URL is `--url` (https, or loopback) or the `workers.dev` one, and must reach the Worker without a login in front. A path, query or fragment is refused: only the origin is used, so the host must send every path, `/__organism/…` included, to the Worker. Without `--yes` it wants the Worker's name typed on a terminal.

What it does: reads the live deployment, the version's settings, the latest version and the class; uploads the latest version again as a trial; uploads a copier as a new version that inherits the secrets and plain bindings, has every Durable Object class of the Worker and only the public key of the run; uploads the latest version again, so that the copier isn't the latest, and checks it; prints the restore command (and deploys nothing if it can't); deploys the copier at 100% with code update mode `immediate`; copies the named objects; deploys the recorded versions again, and after that restore deletes the copier's version and the trial one. The last upload stays as the latest version, not live: the same code and settings, so `wrangler versions secret put` builds on the Worker's own, and `wrangler secret put` is refused until the next deploy. The file is written like `do export`'s (mode 0600, unencrypted, never over an existing file), with IDs of its own, so the import always needs `--names`.

**The copier as the latest version.** Without `--leave-copier-latest` the command refuses, deploying nothing, when the latest version can't be uploaded again: static assets, containers, no modules, migrations that no deployment has run, or Cloudflare refusing the upload. A field of the latest version that the command doesn't know is left out of the upload, not refused: the command names such fields before the prompt and at the end. Tell the user, who should deploy from source before building on the latest version. Ask the user before passing the flag. If the latest version after an export is a copier, it prints `NEXT STEP`: pass it on. Until the Worker is deployed from its own source (`npx wrangler deploy`), never run `wrangler versions secret put` or deploy the latest version, either would put the copier live.

**Restoring by hand.** It restores after any failure, an interrupt included. It deploys only over its own copier's deployment. Anything else that is live stays, a split with the copier in it included: it then says what is live and which versions it left, and exits with 1. A deployment that came in the same moment as the swap or the restore may have been replaced: it is named, with the command that deploys it again, and the exit code is 1. Ask the user whether to run that. The live versions' bindings are read to tell a copier; another copier there means `NOT restored`. A swap that Cloudflare refused deploys nothing more if the recorded versions are still live. If a copier is live, restore as below before `npx wrangler deploy`, which can fail meanwhile (code 10074, legacy migrations). `wrangler versions deploy` can't be used: it is refused after a secret changed (code 10220). A version that somebody else uploads before the swap, or an upload without an answer, stops the export with nothing deployed. It then uploads and deletes nothing more, and names the versions it left: delete those only with the user's approval.

**After a kill, `NOT restored`, or "can't tell what is live", look before you restore.** The `curl` command it printed (`POST …/workers/scripts/WORKER/deployments?force=true`, with `CLOUDFLARE_API_TOKEN` set) replaces whatever is live, without asking.

1. Read the live deployment afresh, right before you act: `npx wrangler deployments status --name WORKER`. What the command printed earlier doesn't count. `npx wrangler versions view VERSION --name WORKER` shows a version's bindings: a copier has `ORGANISM_OBJECTS`.
2. The copier's version of this export is live with all the traffic, and nobody else deployed: run the `curl` command right away. The approval for the export covers this.
3. The versions from before the export are live: run nothing.
4. Anything else is live, a split that includes the copier too, or somebody may have deployed the copier's version themselves: it is somebody else's deployment. Show the user what is live and what the command would replace it with, and run it only once they decide so explicitly. The approval for the export does not cover it.
5. What is live can't be read: run nothing. Try again, and if it stays so, tell the user and let them decide.

Don't repeat the export instead.

Then check that the Worker answers with its own code. After a kill during the copy the latest version is already the Worker's own. A kill between the uploads can leave a copier as the latest version: a second export replaces it, as does a deploy from source. SIGKILL also leaves the partial file, `.tmp` and six random characters beside `--out`, with objects' data unencrypted (mode 0600): tell the user, and delete it once they agree.

**Report.** Names whose objects hold nothing are listed (20 at most): remove them from the names file, or the import is refused; `import --check` names them (1,000 reasons at most). Objects with data that no name was given for are only counted and are **not in the file**; the count comes from Cloudflare's list, which lags by minutes and is read before the Worker goes down, so it says "at least", or that the list shows none, and misses what was written later. Objects made with `newUniqueId()` have no name, and objects in a jurisdiction are not found, as names are resolved without one. If no name holds data, the export fails without a file, and says that objects in a jurisdiction can't be found by name. **Facets are not detected and their data is left out**; the command warns of it every run, whether or not there are any. Ask whether the class uses `ctx.facets` before relying on the file.

Exit `0`: the file is written and the Worker is restored. Read stderr even then: a warning that it "can't tell whether" the URL still answers as the copier means check the Worker. Exit `1`: no file (restored or never changed, unless it says otherwise), or the file is written but the Worker is not restored (which includes a URL that still answers as the copier a minute after Cloudflare lists the Worker's own versions) or somebody else deployed it meanwhile; read the message. Refused before anything is uploaded: a class not found or key-value-backed, a class name that isn't a plain identifier, an `expecting-transfer` export, an export of a type other than `durable-object` or `worker`, a live version of an earlier copier, no deployment, a latest version that can't be uploaded again (above), and no usable URL. Tables and values that `do export` refuses (above), and an object with the key `__organismd_import`, are refused here too, once the Worker is down. `inspect` and `export` of one object may take 330 s before the first byte and are then not asked again.
