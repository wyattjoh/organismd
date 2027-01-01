# CLI

`organismctl` inspects and maintains a running Organism. Run it on the host, as a user who can open the daemon's Unix socket, which takes no token. Only the `d1` commands also work [over the network](#from-another-machine). To create and deploy apps, use [Alchemy](/docs/deploys).

## Common options

| Option | Applies to | Default |
| --- | --- | --- |
| `--socket <path>` | every command but `daemon` and `layout` | `ORGANISM_SOCKET`, else the [default socket](/docs/configuration). `d1` also reads [`ORGANISM_URL`](#from-another-machine) |
| `--timeout-seconds <n>` | `app`, `token`, `d1`, `kv`, `r2` | `60`, or `600` for [`d1 … import`](#d1) |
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
| `--env KEY=VALUE` | Replace all stored entries. Repeat it for every entry to keep. |
| `--clear-env` | Remove all entries. Cannot be combined with `--env`. |

If a stack manages the app, a later deploy puts back the `--record-requests` value the stack declares, on when it declares none, so set `recordRequests` there too.

**`errors`** lists the app's [errors by type](/docs/observability#errors-by-type), with cleaned messages.

**To restart an app**, set its memory limit to a different value. That starts a new process with the same version, even if the old one hangs. Set it back afterwards if you like, which restarts the app once more. Changing only `--env` does not restart it.

<!-- agents -->
`--env` sets metadata that your code cannot read. Set worker variables in your stack. If the command times out, the daemon carries on; check with `app show`.
<!-- /agents -->

**`rotate-storage-credentials`** gives the app a new bucket key and revokes the old one, without a restart. It is refused when `storageCredentials.mode` is `shared`.

**`delete`** asks you to type the app's name. Scripts must pass `--yes`.

> Deleting an app permanently removes all its data: databases, KV, R2 objects, Durable Objects and queues. There is no undo. If the command fails or times out, deletion may already have begun, so check `app show` first.

`update` and `delete` do not change your Alchemy state. If a stack manages the app, change or destroy the stack instead.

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

Point the `d1` commands at the [API address](/docs/api-tokens#the-api-address) with an admin token, or a deploy token allowed `operator`:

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
