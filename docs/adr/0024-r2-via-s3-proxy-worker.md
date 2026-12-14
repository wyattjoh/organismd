---
status: accepted
---

# Serve R2 bindings through an S3 proxy Worker

workerd's `r2Bucket` binding only sends R2-protocol requests to a service the Config names, and workerd bundles no R2 service ([ADR 0023](0023-stock-workerd-in-cluster-mode.md)). organismd therefore ships one JavaScript R2 service Worker, embedded in its binary. For each App with an R2 binding it emits that Worker once in the App Config, and each binding's props name its `bucket_name`, as the bundled KV namespaces are selected. The Worker translates each R2 operation into S3 requests against the App's store, signed with SigV4 using the App's storage credentials ([ADR 0015](0015-per-app-storage-credentials.md)). The Config carries no key: the Worker reads the Instance's `credentials/aws-credentials` file on each request through a read-only disk service (`__organism-r2-credentials`) that only the R2 Worker can reach, never an App's own Workers, so a rotation reaches it without a Roll. The Worker's `globalOutbound` is an `external` service that reaches only the store's endpoint.

The Worker supports what celld's R2 did: `get` (range, `onlyIf`), `head`, `put` (HTTP and custom metadata, `onlyIf`), `delete` of up to 1000 keys, `list` (`prefix`, `delimiter`, `cursor`, `startAfter`, `include`), and multipart uploads. Like celld, it offers no presigned or public URLs, SSE-C, jurisdictions or storage classes, and no checksums beyond MD5.

Objects live at `<app>/buckets/<bucket_name>/<key>`, with the key unencoded. `httpMetadata` is stored as the standard S3 headers. `customMetadata`, `version`, `uploaded` and `cacheExpiry` go in one JSON user-metadata header, `x-amz-meta-r2`, because S3 lowercases user-metadata names and restricts their characters, so one header per custom key wouldn't round-trip.

## Considered Options

- **A Durable Object index over the `bucket` service**, shaped like workerd's bundled `kv.js`. Rejected: the `bucket` service is whole-object GET, PUT and DELETE, buffered in memory, with no Range, listing, conditionals or multipart. All of that would have to be rebuilt over chunks, and each bucket would be serialized through one object.
- **Drop R2 bindings.** Rejected: Apps that use R2 today would lose it.
- **Keep celld's layout** (`<app>/r2/<bucket_name>/`, percent-encoded keys, its `celld-r2` envelope). This would avoid converting data. Rejected in favour of raw keys, which give Cloudflare's sort order and drop celld's encoding quirk.
- **Sign in organismd**, so the key never enters workerd. Rejected: organismd would sit in an App's request path.

## Consequences

- R2 maps onto S3 almost one-to-one and streams. Multipart uploads live in the store, so they survive a Roll, which they didn't under celld. The proxy keeps upload metadata and part lengths under `<app>/r2-multipart/`, separate from the logical buckets. S3's CompleteMultipartUpload returns an ETag but not the object's size or metadata; reading the current key after completion could describe a concurrent overwrite or find a concurrent delete. The proxy uses the upload's receipts instead, then removes them on completion or abort on a best-effort basis. For multipart, `uploaded` is the upload's initiation time, since S3 stores the object's metadata then and does not report a reliable completion timestamp tied to the resulting version. Completion and all later reads use that same timestamp. App deletion removes the whole Prefix, including any receipts left by interrupted cleanup.
- Reject key spellings the URL parser or store would silently map to another key (dot segments, leading and repeated slashes), rather than folding them or storing percent-encoded substitutes.
- Rotating an App's storage key does not Roll the App: organismd replaces the credentials file in place and the proxy reads the new key on its next request (ORG-195). The disk path is blanked when the App Config Version is hashed, so a rotation never changes the Version.
- The import phase converts celld's `<app>/r2/` objects into the new layout: copy, verify, then delete the old ones. The new root is separate, so the conversion can be rerun after a crash.
- _Amended 2026-12-14 (INFRA-459/460 retention decision):_ the migration does not delete the old objects. It keeps the legacy celld objects and authenticated raw recovery copies. `organism-migrate prune` is a read-only preview with no apply path. Offline Registry `rollback` works only before the first workerd launch attempt and is not a reverse sync of newer state.
- `customMetadata` shares the store's user-metadata cap (2 KiB on AWS S3) with the envelope's other fields.
- A missing key has to answer 404 under the App's credential policy on every backend. On AWS, a policy without `s3:ListBucket` answers 403 instead, which still has to be checked.
