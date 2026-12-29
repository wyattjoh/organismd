# KV

A KV namespace on Organism is a private key-value store that belongs to one app and lives in your object storage bucket. Your worker uses the ordinary Workers KV API. The largest difference from Cloudflare is that there is one copy of the data, next to your worker, and no global edge cache.

## Declare a namespace

```ts
import * as Alchemy from "alchemy";
import * as Cloudflare from "@alchemy.run/cloudflare";
import * as Effect from "effect/Effect";
import * as Organism from "@wyattjoh/organism-alchemy";

export default Alchemy.Stack(
  "Shop",
  { providers: Organism.providers(), state: Organism.state() },
  Effect.gen(function* () {
    const cache = yield* Cloudflare.KV.Namespace("Cache", { title: "cache" });
    yield* Cloudflare.Worker("Api", {
      main: "./worker.ts",
      compatibility: { date: "2026-09-01" },
      env: { CACHE: cache },
    });
  }),
);
```

`title` is optional. Set it if you plan to use the operator commands, because they take the namespace's name. Without it, Alchemy generates one. A name can hold up to 255 ASCII letters, digits, and the characters `_`, `-`, `.`, `:` and `$`.

The name is also the namespace's identity. If you change it, the app starts with a new, empty namespace and the old data stays in the bucket under the old name.

## Where the data lives

workerd, the open source Workers runtime, supplies the KV implementation. It stores each namespace in one SQLite-backed Durable Object: a single-threaded object with its own database. Organism runs workerd so that this object's data is written to your bucket, under the app's prefix. The local disk holds a working copy.

Values up to 64 KiB sit in the SQLite database. Larger values are separate objects in the same prefix. See [state and recovery](/docs/state-and-recovery) for how writes reach the bucket.

Workers joined by service bindings are deployed as one app and share its namespaces. Two separate apps never share one. If you bind the same namespace from two apps, the plan warns you that each will keep its own copy.

## Consistency

A write is acknowledged after the bucket holds it, so a returned `put()` survives the loss of the host.

Reads go through a 64 MB cache in the app's workerd process. That process updates the cache when it writes, so in normal running a read sees earlier writes at once.

The exception is a deploy. For a short time the old and new processes can both serve requests, and a write in one doesn't clear the other's cache. A read may then return a value, or a remembered absence, up to 60 seconds old, or as old as the `cacheTtl` you pass to `get()`. `list()` reads the namespace directly.

KV has no transactions or conditional writes. For counters, locks and anything that reads before it writes, use [Durable Objects](/docs/durable-objects) or [D1](/docs/d1).

## Limits

| Item | Limit |
| --- | --- |
| Key | 512 bytes; not empty, `.` or `..` |
| Value | 25 MiB |
| Metadata | 1,024 bytes |
| Keys in one `list()` page | 1,000 |
| Keys in one bulk `get()` | 100, with 25 MiB of values in total |
| Shortest expiration | 60 seconds |
| `cacheTtl` | 30 seconds minimum, 60 by default |

These come from workerd. There is no daily quota or per-operation charge from Organism, but your storage provider may charge for requests and space. All writes to a namespace go through one object, so its write rate is bounded by that object and by the latency of your bucket. Split a busy namespace into several if that becomes the bottleneck.

## Inspect and change data

`organismctl` talks to the running app, so its writes are visible to the worker at once. The app must be deployed and must bind the namespace.

```sh
organismctl kv shop list cache --prefix user: --limit 50
organismctl kv shop get cache user:42
organismctl kv shop put cache user:42 '{"plan":"pro"}' --expiration-ttl 3600
organismctl kv shop put cache logo --file ./logo.png
organismctl kv shop delete cache user:42
```

`put` also takes `--metadata` with a JSON value and `--expiration` with a Unix time in seconds. With no value and no `--file`, it reads standard input.

Bulk commands read JSON from `--file` or standard input:

```sh
echo '{"entries":[{"key":"a","value":"1"},{"key":"b","value":"2"}]}' \
  | organismctl kv shop bulk put cache

echo '{"keys":["a","b"],"type":"text"}' \
  | organismctl kv shop bulk get cache
```

A bulk put or delete takes up to 1,000 entries, and a bulk get up to 100 keys. Bulk writes are not transactions. Each key succeeds or fails alone, the result reports a status for each, and the command exits with an error if any failed.

## Copy data

There is no export command. To copy a namespace, page through `list` with `--cursor`, read the values with `bulk get`, and write them to the destination with `bulk put`. Carry over metadata and expiration yourself. For binary values, use single `get` and `put` commands.

Don't edit KV's files in the bucket. They are workerd's internal format, not one object per key.

## Differences from Cloudflare

- Data is served from one host. There are no edge locations, so distant readers pay the full round trip.
- Within one running process, reads see writes at once. Cloudflare's KV is eventually consistent worldwide. Don't rely on the stronger behavior if you also deploy the worker to Cloudflare.
- Removing the namespace from your stack doesn't delete its data. Data goes when the whole app is deleted.
- The Cloudflare dashboard, REST API and Wrangler can't see it.
