# KV

A KV namespace belongs to one app and lives in your bucket. Your worker uses the ordinary Workers KV API, but there is no global edge cache.

## Declare a namespace

```ts
const cache = yield* Cloudflare.KV.Namespace("Cache", { title: "cache" });

yield* Cloudflare.Worker("Api", {
  main: "./worker.ts",
  compatibility: { date: "2026-09-01" },
  env: { CACHE: cache },
});
```

`title` names the namespace. If you leave it out, Alchemy generates a name, which is harder to use in operator commands.<!-- agents --> A name can hold up to 255 ASCII letters, digits and the characters `_`, `-`, `.`, `:` and `$`.<!-- /agents -->

> Changing the name gives the app a new, empty namespace. The old data stays in the bucket under the old name.

If two apps bind it, each gets its own copy and the plan warns you. See [apps and workers](/docs/architecture#apps-and-workers).

## Consistency

A `put()` that has returned is stored in the bucket. Reads normally see earlier writes at once.

The exception is a deploy, when the old and new processes can briefly both serve requests. A read may then return a value, or a remembered absence, up to 60 seconds old, or as old as the `cacheTtl` you pass to `get()`. `list()` is not cached.

KV has no transactions or conditional writes. For counters, locks and read-then-write, use [Durable Objects](/docs/durable-objects) or [D1](/docs/d1).

## Limits

| Item | Limit |
| --- | --- |
| Key | 512 bytes; not empty, `.` or `..` |
| Value | 25 MiB |
| Metadata | 1,024 bytes |
| Keys in one `list()` page | 1,000 |
<!-- agents -->
| Keys in one bulk `get()` | 100, with 25 MiB of values in total |
<!-- /agents -->
| Shortest expiration | 60 seconds |
<!-- agents -->
| `cacheTtl` | 30 seconds minimum, 60 by default |
<!-- /agents -->

One object handles all writes to a namespace, so the write rate also depends on the latency of your bucket. Split a namespace that becomes too busy.

## Inspect and change data

The app must be deployed and must bind the namespace. The worker sees changes at once.

```sh
organismctl kv shop list cache --prefix user: --limit 50
organismctl kv shop get cache user:42
organismctl kv shop put cache user:42 '{"plan":"pro"}' --expiration-ttl 3600
organismctl kv shop delete cache user:42
echo '{"keys":["a","b"],"type":"text"}' | organismctl kv shop bulk get cache
```

<!-- agents -->
A bulk put or delete takes up to 1,000 entries, and a bulk get up to 100 keys. Bulk writes are not transactions, so some keys can fail while others succeed. The [CLI](/docs/cli#kv) page has the other options and the bulk formats.
<!-- /agents -->

<!-- agents -->
## Copy data

There is no export command. Page through `list` with `--cursor`, read values with `bulk get`, and write them with `bulk put`. Carry over metadata and expiration yourself. For binary values, use single `get` and `put` commands.

Don't edit KV's files in the bucket. They are in workerd's internal format.
<!-- /agents -->

## Differences from Cloudflare

- Don't rely on the stronger behavior here if you also deploy the worker to Cloudflare.
- Removing the namespace from your stack doesn't delete its data. Deleting the app does.
- The Cloudflare dashboard, REST API and Wrangler can't see it.
