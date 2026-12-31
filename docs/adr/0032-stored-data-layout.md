---
status: accepted
---

# Record each App's storage layout and refuse an unknown one

A workerd release can change how it lays out stored data in the bucket and start normally on data in the old layout: it serves every Durable Object, D1 database, KV namespace and Queue empty, with no error, and its first writes destroy what was there. Nothing in the bucket said which layout an App's data was in, so organismd could not tell.

## Decision

- **An App's Registry record holds its layout**: `layout`, an object with `number` and, while a conversion is under way, `convertingTo`. A record without it is in layout 1, and layout 1 is never written, so existing records stay byte for byte as an earlier organismd reads them.
- **Each organismd needs one layout**, the one its pinned workerd reads, now 2. It is looked up from the release (`layout_of` in `src/workerd.rs`), so a version bump can't forget it: organismd refuses to start on a release whose layout nobody has recorded. A new App records it.
- **Any other layout, and any `convertingTo`, is refused.** organismd tells a layout it knows but hasn't converted from one it doesn't know.
- **A refused App is tracked but never run or written.** It keeps its name, port block and Service labels, and shows the reason as `startError`. No Instance starts or is retried, and nothing is written to its record, Prefix, secrets or storage credentials. Commit, `PATCH`, takeover, credential rotation, Operator requests and `DELETE` answer 409 with the reason.
- **An unfinished delete waits only in a layout organismd doesn't know**, or on the way to one. Its tombstone then deletes nothing until an organismd that knows the layout finishes it. In a known layout, converted or not, organismd finishes it: emptying the Prefix takes no conversion. A finished delete's record doesn't keep a new App of that name out.

## Consequences

- Other Apps are served as usual.
- An organismd older than this decision skips a record that has a `layout`, as it does any record with a field it doesn't know. It does not serve the App, but does not show it either.
- [ADR 0033](0033-convert-stored-data.md) converts an App in layout 1 when organismd needs layout 2.
