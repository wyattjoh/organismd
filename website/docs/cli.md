# CLI

`organismctl` inspects and maintains a running Organism. Run it on the host, as a user who can open the daemon's Unix socket, which takes no token. The `d1` and `do` commands also work [over the network](#from-another-machine), and [`cloudflare export`](#cloudflare-export) talks to Cloudflare, not to an Organism. To create and deploy apps, use [Alchemy](/docs/deploys).

## Common options

| Option | Applies to | Default |
| --- | --- | --- |
| `--socket <path>` | every command but `daemon`, `layout` and `cloudflare` | `ORGANISM_SOCKET`, else the [default socket](/docs/configuration). `d1` and `do` also read [`ORGANISM_URL`](#from-another-machine) |
| `--timeout-seconds <n>` | `app`, `token`, `d1`, `do`, `kv`, `r2` | `60`, or `600` for [`d1 … import`](#d1) |
| `--help`, `--version` | `organismctl` (`--help` on every command) | |

Commands exit with `0` on success, `1` on failure and `2` on incorrect arguments. Errors go to standard error.

## daemon

```sh
organismctl daemon --config /etc/organism/organism.jsonc
```

Runs the daemon in the foreground. See [install](/docs/install) for running it as a service.

## layout

```sh
organismctl layout back --config /etc/organism/organism.jsonc --all
organismctl layout back --config /etc/organism/organism.jsonc --app shop
```

Prepares stored data for an earlier release. Stop the daemon first, and run it with the daemon's user and environment. [Go back to an earlier release](/docs/maintenance#go-back-to-an-earlier-release) has the steps.

It prints a line for each app and exits with `1` if any app failed. You can run it again.

## status

```sh
organismctl status [--json]
```

Shows every app and the state of the host. [Observability](/docs/observability) explains the output.

## app

```sh
organismctl app show shop [--json]
organismctl app errors shop [--range 24h|7d|30d] [--json]
organismctl app config shop [--json]
organismctl app update shop --memory-mb 512 [--json]
organismctl app update shop --record-requests off
organismctl app update shop --protect on
organismctl app update shop --storage-warn-at-mb 1024
organismctl app rotate-storage-credentials shop [--json]
organismctl app delete shop [--yes]
```

**`show`** prints settings, version, port, workers, addresses and errors. `--json` also prints the values of environment entries.

**`config`** prints the deployed configuration as JSON. If the app has several workers, it shows only the one deployed last; use `show --json` for all of them.

**`update`** changes settings:

| Flag | Effect |
| --- | --- |
| `--memory-mb <n>` | Set the [memory limit](/docs/resources) and start a new process. `auto` returns to an even share. |
| `--record-requests on\|off` | Record the app's [request counts](/docs/observability#request-metrics), on by default, and start a new process. |
| `--protect on\|off` | Refuse to [delete](#protect-an-app) the app while on. The app keeps running as it is. |
| `--storage-warn-at-mb <n>` | [Warn](#storage-warning) when the app stores more than `n` MB. `none` removes the limit. The app keeps running as it is. |
| `--env KEY=VALUE` | Replace all stored entries. Repeat it for every entry to keep. |
| `--clear-env` | Remove all entries. Cannot be combined with `--env`. |

If a stack manages the app, change the setting there too. The next deploy that changes the app puts back what the stack declares, or the default when it declares nothing: recording on, no protection, no storage warning. A deploy with nothing to change leaves your `app update` value in place.

**`errors`** lists the app's [errors by type](/docs/observability#errors-by-type), with cleaned messages.

**To restart an app**, set its memory limit to a different value. That starts a new process with the same version, even if the old one hangs. Set it back afterwards if you like, which restarts the app once more. Changing only `--env` does not restart it.

<!-- agents -->
`--env` sets metadata that your code cannot read. Set worker variables in your stack. If the command times out, the daemon carries on; check with `app show`.
<!-- /agents -->

**`rotate-storage-credentials`** gives the app a new bucket key and revokes the old one, without a restart. It is refused when `storageCredentials.mode` is `shared`.

**`delete`** asks you to type the app's name. Scripts must pass `--yes`.

> Deleting an app permanently removes all its data: databases, KV, R2 objects, Durable Objects and queues. There is no undo. If the command fails or times out, deletion may already have begun, so check `app show` first.

`update` and `delete` do not change your Alchemy state. If a stack manages the app, change or destroy the stack instead.

### Protect an app

A protected app can't be deleted: `app delete`, the API and `alchemy destroy` are refused until you turn protection off with `organismctl app update shop --protect off`. In a stack, set `organism: { protect: true }`. This guards against accidents, not against anyone who may deploy the app.

An older organismd neither runs nor lists a protected app, so turn protection off before a downgrade.

### Storage warning

Give an app a limit with `organismctl app update shop --storage-warn-at-mb 1024`, or `organism: { storageWarnAtMb: 1024 }` in a stack. MB means the same as for `--memory-mb`. Above it, `status`, `app show` and the console show a warning. It is not a quota: nothing is blocked.

The warning follows the last [measured use](/docs/observability), so it can be about an hour late.

An older organismd neither runs nor lists an app with a limit, so remove it before a downgrade.

## tailnet

```sh
organismctl tailnet policy
```

Prints the [tailnet policy](/docs/tailscale#print-the-policy) your deployed apps need. It changes nothing.

## token

[API tokens](/docs/api-tokens) explains the roles and has examples.

```sh
organismctl token create --name <name> --admin
organismctl token create --name <name> --observer
organismctl token create --name <name> --stack <name> --stage <pattern>
organismctl token list [--json]
organismctl token revoke <id>
```

`create` prints the token once, alone on standard output.

| Flag | Meaning |
| --- | --- |
| `--stack <name>` | The one stack a deploy token may touch. Needs `--stage`. |
| `--stage <pattern>` | A stage, exact or ending in `*`. Repeatable. |
| `--app <pattern>` | App names it may create. Without it, any free name. Repeatable. |
| `--allow <list>` | Extra rights: `create`, `delete`, `operator`. Comma-separated. |
| `--expires <YYYY-MM-DD>` | Stops working at the start of that day, UTC. |
| `--json` | Print the full answer. |

## Data commands

The `d1`, `kv` and `r2` commands go through the app's running process, so they fail while the app is down or in the middle of a deploy. They reach only resources that the app's workers bind. Only one can run against an app at a time; a second is refused with a `409`. Uploads are limited by `operator.maxBodyBytes`, 100 MiB by default.<!-- agents --> The daemon first writes each upload to its `TMPDIR`, `/tmp` by default, so leave room there.<!-- /agents -->

### d1

```sh
organismctl d1 shop execute orders --command 'select count(*) from orders'
organismctl d1 shop migrations list orders
organismctl d1 shop import orders orders.sql --check
organismctl d1 shop import orders orders.sql
```

> `execute` runs any SQL against the live database, writes included, without asking first.

Name the database by its deployed identity, which `app config` shows.

`import` replaces a database with a Cloudflare D1 export. [Move a database from Cloudflare](/docs/d1#move-a-database-from-cloudflare) has the steps.

| Flag | Meaning |
| --- | --- |
| `--check` | Write nothing, and print what an import with the same flags would find. |
| `--replace` | Delete the rows that the database holds. |
| `--drop-missing` | Drop the tables that the export lacks, with their rows. |
| `--assume-migrated` | Take an export without a migration history, and keep the app's. |
| `--force` | Import even if the app's memory limit seems too low. |
| `--timeout-seconds <n>` | How long the command waits for each answer: 600 for `import`, 60 for the other `d1` commands. |

`import` exits with 0 once the data is imported, and with 1 if it failed or if the outcome is unclear, which the error says. If Ctrl-C stopped it, it exits with 130, after SIGTERM with 143, and when its terminal closed (SIGHUP) with 129; under `nohup` it goes on. `--check` exits with 0 if the import would go ahead, and with 1 if not.

<!-- agents -->
An import stopped before it puts the tables in place leaves the live data unchanged, and tries for up to 10 seconds to remove its temporary tables; the next import removes any that are left. Once it is putting the tables in place, it waits for the outcome and reports that instead; a second Ctrl-C exits at once, with the outcome unclear. Progress goes to standard error. Codes 1, 129, 130 and 143 can also follow an import that took effect, when the row counts differ or were not compared; the error says so.

Organism itself ends any request to a database after `rollTimeoutSeconds`, 120 by default, and restarts the app, since its SQL may still run. A higher `--timeout-seconds` doesn't change that.
<!-- /agents -->

#### From another machine

Point the `d1` and [`do`](#do) commands at the [API address](/docs/api-tokens#the-api-address) with an admin token, or a deploy token allowed `operator`:

```sh
export ORGANISM_URL=https://organism-api.your-tailnet.ts.net
export ORGANISM_API_TOKEN=organism-api...
organismctl d1 shop migrations list orders
```

<!-- agents -->
The first of these wins: `--socket`, `ORGANISM_URL`, `ORGANISM_SOCKET`, the default socket. Setting both variables without `--socket` is an error, as is a URL without a token. An empty variable counts as unset. The URL is `http` or `https`, may have a path, and holds no user name, password or query. Redirects and `HTTP_PROXY`-style variables are ignored. The chosen target is printed to standard error.
<!-- /agents -->

### kv

```sh
organismctl kv shop get cache greeting
organismctl kv shop put cache greeting 'hello' --expiration-ttl 3600
organismctl kv shop put cache logo --file logo.png --metadata '{"type":"image/png"}'
organismctl kv shop delete cache greeting
organismctl kv shop list cache --prefix user: --limit 100
echo '{"keys":["a","b"]}' | organismctl kv shop bulk get cache
```

`put` takes the value as an argument, from `--file`, or from standard input. `--expiration-ttl` is a number of seconds, at least 60, and `--expiration` is a Unix time in seconds. `list` returns one page; pass its cursor to `--cursor` for the next.

<!-- agents -->
`bulk get`, `bulk put` and `bulk delete` read JSON from `--file` or standard input. `get` and `delete` take `{"keys": [...]}`, and `put` takes entries:

```json
{ "entries": [{ "key": "a", "value": "1" }, { "key": "b", "value": "2", "expirationTtl": 3600 }] }
```

Bulk writes are not atomic. The output lists every result, and the command exits with `1` if any key failed.
<!-- /agents -->

### r2

```sh
organismctl r2 shop put photos cat.jpg --file cat.jpg --content-type image/jpeg
organismctl r2 shop head photos cat.jpg
organismctl r2 shop get photos cat.jpg --range bytes=0-99 > first-100-bytes
organismctl r2 shop delete photos cat.jpg
organismctl r2 shop list photos --prefix 2026/ --delimiter /
echo '{"keys":["a.jpg","b.jpg"]}' | organismctl r2 shop multi-delete photos
```

<!-- agents -->
`list` also takes `--limit`, `--cursor` and `--start-after`. `multi-delete` accepts up to 1,000 keys.
<!-- /agents -->

## do

```sh
organismctl do shop export Room --out rooms.ndjson
organismctl do shop import Room rooms.ndjson
organismctl do shop discard
```

These copy the [Durable Objects](/docs/durable-objects) of a class to a file, and from a file into a class.

### export

Exports every [Durable Object](/docs/durable-objects) of a class to a new file, with its tables, key-value data and alarm.

> **The app is down for the whole export**, and starts again when it ends. The file is sent as it is read, so a slow connection makes the outage longer. For a large class, run the command on the host.

The command says so, but does not ask first.<!-- agents --> If several workers of the app have a class of that name, add `--worker <script>`.<!-- /agents -->

**The file holds the app's data unencrypted.** Only your user can read it. It must not exist before.

If the export fails or you interrupt it, there is no file and the app starts again. Deploys and other changes to the app are refused with a `409` meanwhile.

It works [from another machine](#from-another-machine) too. `--timeout-seconds` limits how long the daemon may send nothing, not the whole export.

<!-- agents -->
The command exits with `0` once the file is complete and the app runs. If the file is complete but the app does not start, it keeps the file, says so and exits with `1`. The file is JSON lines, and its last line has the number of objects and a SHA-256 digest, which the command has checked. An object is named by its ID.
<!-- /agents -->

### What cannot be exported

An export never leaves data out. If it meets something it cannot copy, it stops, names the object and the table or key, and the app starts again:

- Contentless FTS5 tables, and other virtual tables that cannot be read back. Other FTS5 tables and R-trees work.
- An FTS5 table over another table (`content='posts'`) whose index differs from that table, for example because it leaves out drafts. An import builds the index from the table again, so the drafts would become searchable. If that is fine, run FTS5's `rebuild` command in the app and export again.
- Keys, table names and SQL with an unpaired surrogate, which is half of a character such as an emoji.
- Key-value data that holds a `Request`, `Response`, `Blob` or a stub.
- Objects with facets, the child objects that your code makes with `ctx.facets`.

### If the daemon stops during an export

The export ends without a file. The app starts with the next daemon, which after a crash first waits until nothing of the export can still be running.

An earlier release does not start or list an app whose export was cut short by a crash. Start a release with this command first.

### import

```sh
organismctl do shop import Room rooms.ndjson --check
organismctl do shop import Room rooms.ndjson
```

Writes the objects of an exported file into a class that the app already has.

> **The app is down for the whole import**, and starts again when it ends. The command says so, but does not ask first.

The whole file is uploaded and checked before the app stops, so a slow connection does not make the outage longer. With the app stopped, the daemon tries the tables and key-value data and looks for objects that hold data. It also refuses to import into an object that has facets, the child objects that your code makes with `ctx.facets`. Only then does it write.

**Until writing begins, Ctrl-C or a lost connection cancels the import.** Nothing was written, and the app starts again. **After that, the daemon finishes the import without the command** and starts the app. If the command can't tell which of the two it is, it says so.

| Flag | Effect |
| --- | --- |
| `--check` | Report what the import would do, and change nothing. The app keeps running. |
| `--names <file>` | The objects' names, one on each line, for a class whose IDs differ. |
| `--skip-unnamed` | Leave out objects that `--names` doesn't name. Without it, they are refused. |
| `--replace` | Overwrite objects that hold data. **That data is gone for good.** |
| `--worker <script>` | The worker, if several have a class of that name. |

**`--check` can't tell everything**, because the app is running. It lists objects that may hold data, but not whether they do, and it doesn't try the file's SQL and values. The import does both before it writes.<!-- agents --> `--check` exits with `1` if the import would be refused, and also if objects may hold data and `--replace` isn't given.<!-- /agents -->

**When you need `--names`:** an object keeps its ID only in a class with the same identity: the same worker name and class name as when the class was first deployed. In any other class, an object that your code opens by name gets a new ID, which only its name leads to. An object made with `newUniqueId()` has no name, so it can't be moved there.

<!-- agents -->
Empty lines in the names file are skipped. A line that starts with a double quote is read as a JSON string, for a name that holds a newline or starts with a quote. A name given twice, or one that no object in the file has, is refused. A name with an unpaired surrogate can't be given with this command.

The daemon takes one upload at a time, and refuses a second with a `503`. An upload may take 10 minutes plus the file's size at 64 KiB/s. It needs twice the file's size and 1 GiB free on the disk of `dataDir`. Alarms that are overdue run when the app starts.
<!-- /agents -->

**Memory:** an import needs a [limit](/docs/resources#memory-for-an-import) of at least 256 MB, and more for large rows or values. If the app has less, the import is refused before the app stops, and the message names the figure. Large objects need more than that figure, and nothing checks for it: for an object of several hundred MB, give the app 2 GB or more for the copy, for an export too.

### If an import fails

If it fails before it writes, nothing has changed and the app starts again. An app that an earlier import left stopped stays stopped.

**If it fails while it writes, the app stays stopped**, so that it never serves half of the data. `organismctl app show shop` says why. This also happens if the daemon stops or crashes meanwhile. You have three ways out:

- **Run the same import again**, with the same file and flags. It goes on where it stopped.
- **Give it up** with `organismctl do shop discard`. This empties the object that was half written, keeps those that are whole, and starts the app. Data that `--replace` overwrote does not come back. To import again later, add `--replace`.
- **Delete the app**, with all its data. If it is [protected](#protect-an-app), turn that off first.

Deploys and other changes are refused with a `409` until then, except `--protect` and a new memory limit: `organismctl app update shop --memory-mb 1024`. The next import uses it.

<!-- agents -->
A few things are found only while writing: a full-text index over a view or over generated columns that is too large to build, an index over an expression that is too large to build, and a row that only SQLite refuses. If the same import fails again for such a reason, discard it.

An earlier release, without these commands, does not start or list an app that is stopped for an import. Finish or discard the import first.
<!-- /agents -->

## cloudflare export

```sh
organismctl cloudflare export my-worker Room --names names.txt --out rooms.ndjson
```

Copies the named [Durable Objects](/docs/durable-objects#move-objects-from-cloudflare) of a class from a Worker on Cloudflare to a new file, which [`do import`](#import) takes with the same `--names`.

> **The whole Worker is down meanwhile.** The command says what that means and asks for the Worker's name first.

> **Nobody may upload or deploy to the Worker while an export runs**, CI included. Pause automatic deploys first. Cloudflare has no lock for this, so another deployment can be replaced.

The API token is read from `CLOUDFLARE_API_TOKEN` and needs **Workers Scripts: Edit**.

| Flag | Effect |
| --- | --- |
| `--names <file>` | The objects' names, one on each line. Required. |
| `--out <file>` | The file to create, which must not exist. Required. |
| `--account <id>` | The account. Default: `CLOUDFLARE_ACCOUNT_ID`. |
| `--url <url>` | Where the Worker answers. No path, query or fragment; the host must send every path to the Worker. Default: its `workers.dev` URL. |
| `--yes` | Don't ask before taking the Worker down. |
| `--leave-copier-latest` | Export even if the copier has to stay the Worker's latest version. Default: refuse. |

The command exits with `0` once the file is written and the Worker runs its own versions again, else with `1`. A warning that it can't tell whether the URL still answers as the copier can come with `0`: check the Worker.

If it says the Worker is **not restored** (which can also come with a whole file), can't tell what is live, or was killed, look before you restore, as the command it prints replaces whatever is live:

1. Run `npx wrangler deployments status --name my-worker`.
2. If only the copier's version is live, run the printed command.
3. If your own versions from before the export are live, there is nothing to restore.
4. If anything else is live, a split that includes the copier too, or somebody else deployed the copier's version, run the command only once you have decided to replace their deployment.

The command uploads your latest version again afterwards, so that the copier is not the latest one. It isn't deployed, so `wrangler secret put` works again after your next deploy. If the command prints **NEXT STEP**, do that before anything else.

<!-- agents -->
- `--url` must be `https`, except for this machine. Without a terminal, `--yes` is needed.
- Ctrl-C, SIGTERM and a closed terminal end the export and still restore the Worker. Only a kill does not.
- A failed export writes no file. It also fails if none of the names holds data.
- It restores only over its own copier. If anything else is live, that stays: the command changes nothing more, says what is live and which versions it left, prints the command that restores, and exits with `1`. The file is written if the copy was complete.
- A deployment made in the same moment as the swap or the restore may be replaced. It is then named, with the command that deploys it again, and the exit code is `1`.
- A version that somebody else uploads before the Worker goes down stops the export, with nothing deployed.
- While a copier is live, restore as above before `npx wrangler deploy`, which can fail with code 10074 for a Worker with `migrations`.
- One object may take 330 seconds before its first byte.
- Restoring by hand: the command prints a `curl` command, with the values filled in, before it deploys anything. It needs `CLOUDFLARE_API_TOKEN` set. If it can't be printed, nothing is deployed.
- It refuses, before anything is uploaded: a class that isn't there or has key-value storage, a class of the Worker whose name isn't a plain identifier, a class that is `expecting-transfer`, an export of a type other than a Durable Object or Worker, and a live version left by an earlier copier.
- It also refuses, unless `--leave-copier-latest` is passed, a Worker whose latest version can't be uploaded again: one with static assets or containers, without modules, with migrations that no deployment has run, or one Cloudflare refuses. The copier then stays the latest version, and `wrangler versions secret put` or deploying the latest version would put it live until you deploy from your own source.
- A setting of the latest version that the command doesn't know doesn't stop it. The upload of your code may lack it, so the command names it: deploy from your own source before building on that version.
<!-- /agents -->
