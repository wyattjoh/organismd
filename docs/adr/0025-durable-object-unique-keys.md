---
status: accepted
---

# Durable Object uniqueKeys

workerd derives every Durable Object ID from its namespace's `uniqueKey`, and keys a namespace's storage in the bucket by a hash of it, so a key, once used, is permanent: changing it starts the namespace empty ([ADR 0023](0023-stock-workerd-in-cluster-mode.md)). celld derives IDs with the same algorithm (SHA-256 of a key string, then HMAC-SHA-256 over the name, truncated to 16 bytes, then a 16-byte HMAC over that half), under the key `cells:v1:<len(script)>:<script>:<class>`.

## Decision

- **An App's class keeps celld's key.** A Durable Object class first hosted by Worker `<script>` as `<class>` gets the `uniqueKey` `cells:v1:<len(script)>:<script>:<class>`, with `len` the script's length in bytes. Every object ID an App holds today, `idFromName` and `newUniqueId` alike, stays valid under workerd, and the celld import copies each object under its own actor ID. The string is one path component, as cluster mode requires.
- **The Registry is the authority.** Each App's Registry record holds a map from each class (hosting Worker and class name) to its `uniqueKey`, including retired classes. A class seen for the first time gets the derived key. A Commit's `renamed_classes` and `transferred_classes` steps carry a key to the class's new name or hosting Worker, so renames and transfers keep their objects. A Commit that would change a recorded key is refused.
- **Only the current Commit acknowledges a move.** During a Roll, the App's current acknowledged Artifacts can prove that the same physical source and destination already moved. The destination keeps its recorded assignment and the source must be neither held nor requested live. Dropping the declaration drops the evidence; neither staged candidates nor another App's Commit can supply it.
- **A held key is refused.** A Commit is refused, naming the holder, when a new class's derived key is held by another class, live or retired; for example, a new `A` after `A` was renamed to `B`. Hosting a retired class again under its own name takes its own key back and serves its objects again.
- **Bundled services take reserved keys**: `organism:kv`, `organism:d1`, `organism:queues` and `organism:cron`. They can't collide with an App's keys, which all start `cells:v1:` and a digit. Their data is converted by content at import, since workerd lays it out differently from celld.
- **Workflows keep workerd's key**, `miniflare-workflows-<name>`, so a Workflow name identifies one definition within an App. One Worker can bind that definition under several names. The Commit refuses competing definitions with a different hosting Worker, class, or supported settings.
- **Keys are not secret.** They are derived from the App Config, with no `durableObjectUniqueKeyModifier`, as celld's are. A recorded key can be derived again from its first hosting Worker and class, so losing a key loses only a rename.
- A Worker's name still can't change once it is deployed ([ADR 0013](0013-worker-is-the-deploy-unit.md)).

This replaces [ADR 0021](0021-workflows-retired-classes-and-domain-backfill.md)'s refusal of Durable Object renames and transfers. Its retirement of classes, which keeps their objects, stands.

## Considered Options

- **`<worker>-<class>`**, as `workerd deploy` names a wrangler project's classes. Rejected: the import would have to derive `idFromName` IDs again from celld's persisted names, and every `newUniqueId` ID an App stored would fail `idFromString`.
- **A random key per class, kept in the Registry.** Its IDs couldn't be forged, but a lost record would lose the namespace, and the import would break every stored ID.
- **Keys recorded in Alchemy state** and sent in each Commit. Rejected: losing the state, or deploying from another stack, would lose a renamed class's key, while the Registry sits in the bucket beside the data it addresses.
- **Keys replayed from the Artifact's migration history.** Rejected: the provider keeps no history and emits `new_sqlite_classes` on every Commit.
- **celld's bundled keys** (`cells:v1:kv:__KvNamespace` and the others). Rejected: only D1 object IDs would line up, and the import converts bundled data by content anyway.
- **A secret `durableObjectUniqueKeyModifier` per App.** Its IDs couldn't be forged, but it breaks ID compatibility, must be sealed and kept forever, and guards a boundary [ADR 0019](0019-app-workers-share-one-trust-boundary.md) already draws around the App.

## Consequences

- An App's keys carry celld's `cells:v1:` format for good, long after celld is gone.
- A Worker renamed by its first Commit under workerd still starts its classes empty; carrying keys across a Worker rename is left for later.
