# CLI

`organismctl` is both the daemon and the tool for managing it. Management commands talk to the daemon over its Unix socket, so run them on the host as a user who can open that socket. They do not work over the network and take no token. To deploy from elsewhere, use [Alchemy](/docs/deploys) with the TCP API.

There is no `deploy` command. Alchemy creates and deploys apps; `organismctl` inspects and maintains them.

## Common options

| Option | Applies to | Default |
| --- | --- | --- |
| `--socket <path>` | every command but `daemon` | `ORGANISM_SOCKET`, else the [default socket](/docs/configuration) |
| `--timeout-seconds <n>` | `app`, `token`, `d1`, `kv`, `r2` | `60` |
| `--help`, `--version` | `organismctl` (`--help` on every command) | |

If your daemon uses a custom socket, set the variable once:

```sh
export ORGANISM_SOCKET=/run/organism/organismd.sock
```

Commands exit with `0` on success and `1` on failure, with the error on standard error. Incorrect arguments exit with `2`.

## daemon

```sh
organismctl daemon --config /etc/organism/organism.jsonc
```

Runs the daemon in the foreground. `--config` falls back to `ORGANISM_CONFIG`, then to the default path. See [install](/docs/install) for running it as a service.

## status

```sh
organismctl status [--json]
```

Shows every app, its process, and the state of the sandbox, storage credentials, Tailscale and public endpoint. [Observability](/docs/observability) explains the output.

## app

Manage an app that already exists.

```sh
organismctl app show shop [--json]
organismctl app config shop [--json]
organismctl app update shop --memory-mb 512 [--json]
organismctl app rotate-storage-credentials shop [--json]
organismctl app delete shop [--yes]
```

**`show`** prints settings, version, port, workers, addresses and errors. It lists the names of environment entries. `--json` includes their values.

**`config`** prints the deployed configuration as JSON. Here `--json` means compact output. If the app has several workers, this shows only the one deployed last; use `show --json` to list them all.

**`update`** changes settings. Give at least one of these:

| Flag | Effect |
| --- | --- |
| `--memory-mb <n>` | Set the memory limit. |
| `--memory-mb auto` | Return to an even share of the [budget](/docs/resources). |
| `--env KEY=VALUE` | Replace all stored entries. Repeat it for every entry to keep. |
| `--clear-env` | Remove all entries. Cannot be combined with `--env`. |

A new memory limit starts a new process beside the old one and then switches over. That can take longer than the 60-second default. If the command times out, the daemon carries on; check with `app show`.

`--env` does not set worker variables. It changes metadata stored with the app, which your code cannot read. Set variables in your stack.

**`rotate-storage-credentials`** gives the app a new bucket key and revokes the old one, without a restart. It is refused when `storageCredentials.mode` is `shared`.

**`delete`** permanently removes the app and all its data: databases, KV, R2 objects, Durable Objects and queues. There is no undo and no option to keep the data. It asks you to type the app's name. Scripts must pass `--yes`. If it fails or times out, deletion may already have begun, so check `app show` before you do anything else.

`update` and `delete` do not change your Alchemy state. For an app that a stack manages, change or destroy the stack instead.

## token

Create and revoke tokens for the TCP API. [API tokens](/docs/api-tokens) explains the roles.

```sh
organismctl token create --name laptop --admin
organismctl token create --name monitoring --observer --expires 2027-06-30
organismctl token create --name shop-ci --stack Shop --stage prod --stage 'pr-*' --allow create,delete
organismctl token list [--json]
organismctl token revoke <id>
```

`create` needs `--name` and exactly one role: `--admin`, `--observer`, or `--stack` for a deploy token.

| Flag | Meaning |
| --- | --- |
| `--stack <name>` | The one stack a deploy token may touch. Needs `--stage`. |
| `--stage <pattern>` | A stage, exact or ending in `*`. Repeatable. |
| `--app <pattern>` | App names it may create. Without it, any free name. Repeatable. |
| `--allow <list>` | Extra rights: `create`, `delete`, `operator`. Comma-separated. |
| `--expires <YYYY-MM-DD>` | Stops working at the start of that day, UTC. |
| `--json` | Print the full answer. |

The token is printed once, alone on standard output, so you can pipe it into a secret store. Messages go to standard error.

## d1

```sh
organismctl d1 shop execute orders --command 'select count(*) from orders'
organismctl d1 shop migrations list orders
```

`execute` runs SQL against a live database, writes included, without asking first. Both commands print JSON; `--json` makes it compact. The database is named by its deployed identity, which `app config` shows.

## kv

```sh
organismctl kv shop get cache greeting
organismctl kv shop put cache greeting 'hello' --expiration-ttl 3600
organismctl kv shop put cache logo --file logo.png --metadata '{"type":"image/png"}'
organismctl kv shop delete cache greeting
organismctl kv shop list cache --prefix user: --limit 100
echo '{"keys":["a","b"]}' | organismctl kv shop bulk get cache
```

`get` writes the raw value to standard output. `put` takes the value as an argument, from `--file`, or from standard input. `--expiration` takes a Unix time in seconds, `--expiration-ttl` a number of seconds, at least 60. `list` returns one page; pass its cursor to `--cursor` for the next.

`bulk get`, `bulk put` and `bulk delete` read JSON from `--file` or standard input. `get` and `delete` take `{"keys": [...]}`. `put` takes entries:

```json
{ "entries": [{ "key": "a", "value": "1" }, { "key": "b", "value": "2", "expirationTtl": 3600 }] }
```

Bulk writes are not atomic. Each key succeeds or fails alone, the output lists every result, and the command exits with `1` if any failed.

## r2

```sh
organismctl r2 shop put photos cat.jpg --file cat.jpg --content-type image/jpeg
organismctl r2 shop head photos cat.jpg
organismctl r2 shop get photos cat.jpg --range bytes=0-99 > first-100-bytes
organismctl r2 shop delete photos cat.jpg
organismctl r2 shop list photos --prefix 2026/ --delimiter /
echo '{"keys":["a.jpg","b.jpg"]}' | organismctl r2 shop multi-delete photos
```

`list` also takes `--limit`, `--cursor` and `--start-after`. `multi-delete` accepts up to 1,000 keys.

The `d1`, `kv` and `r2` commands go through the app's running process, so they fail while the app is down or in the middle of a deploy. Only one can run against an app at a time; a second is refused with a `409`. They reach only resources that the app's deployed workers bind. Uploads are limited by `operator.maxBodyBytes`, 100 MiB by default.
