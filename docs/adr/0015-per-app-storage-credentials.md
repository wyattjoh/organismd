---
status: accepted
---

# Give each App storage credentials that reach only its own Prefix

Every Node held organismd's own bucket credentials ([ADR 0002](0002-one-app-one-fleet-one-prefix.md)), so a Worker that escaped V8 could read, rewrite or delete another App's Prefix and everything under `_organism/`: the Registry, the Bucket lease, Brokered secrets, State and Artifacts. Landlock ([ADR 0011](0011-landlock-node-sandbox-and-public-endpoint.md)) confines a Node on the host, not in the bucket. So the operator now picks a storage credential mode in `storageCredentials`: `shared` (the default, today's behaviour, with a startup warning), `prefix` (one bucket; each App gets a key whose policy reaches only `<app>/`), or `bucketPerApp` (a bucket and a bucket-scoped key per App, for stores such as R2 that can't scope a key by prefix; refused until it has a backend). In `prefix` mode organismd issues the App's key with the store's admin API before its first Node starts, proves it (a write and delete inside the Prefix succeed; writes to `_organism/` and a sibling Prefix, and listing the whole bucket or a sibling Prefix, are refused), stores it encrypted to the secrets identity beside the App's Brokered secrets (`_organism/secrets/<app>/<created>/storage-credentials.age`), and hands it to the App's Node, its `celld deploy` and its operator commands. organismd alone keeps its own credentials, for `_organism/`, for reading an App's Deployment pointer, and for deleting a Prefix ([ADR 0007](0007-destroy-deletes-prefix.md)). A restart, or a new holder of the Bucket lease, reuses the stored key. Deleting an App revokes its key once its Prefix is gone.

Issuing sits behind one interface, `CredentialBackend` (`issue`, `probe`, `revoke`), with one implementation per store; `shared` is an implementation that hands out organismd's own credentials, so both modes run one lifecycle. MinIO is the first `prefix` backend: a user and a canned policy per App, created through MinIO's admin API from Rust. The policy is the one PRO-272's spike found celld needs on MinIO and SeaweedFS: `s3:GetObject`, `s3:PutObject`, `s3:DeleteObject` and `s3:AbortMultipartUpload` on `<bucket>/<app>/*`, and `s3:ListBucket` on the bucket conditioned on `s3:prefix` `<app>/*`.

## Considered Options

- **Short-lived credentials through the AWS credential chain.** celld's object store refreshes chain credentials, but reads static `AWS_*` keys once at start and never again. Serving refreshed credentials needs an endpoint organismd would run for every Node; long-lived scoped keys, rotated with a Roll, need nothing new in celld ([ADR 0001](0001-stock-celld-only.md)). Kept as a later option.
- **A bucket per App everywhere.** Isolates on any store, but moving an existing Organism means copying every Prefix, and each App costs a bucket. Prefix-scoped keys need no copy where the store supports them.
- **Issuing on every start.** Simpler (nothing stored), but each start rotates every App's secret, and a second daemon taking over the lease would cut off Nodes it doesn't own yet. Storing the key beside the Brokered secrets, encrypted to the identity organismd already holds, lets any lease holder reuse it.

## Consequences

- In `prefix` mode a V8 escape reaches only its own App's Prefix: it can't read or write another App's Deployment or data, list other Prefixes, or touch `_organism/`. This closes the shared-credentials consequence of ADR 0002 and ADR 0011.
- `prefix` mode needs the `secrets` section, whose identity encrypts the stored keys; organismd refuses to start without it.
- The admin identity (organismd's own credentials unless `adminAccessKeyId` and a 0600 `adminSecretKeyFile` name another) can create users and policies, so organismd's environment holds more power than before; it stays non-dumpable and no celld process inherits its environment.
- A store that ignores the policy fails the probe, so the App's create fails rather than running unconfined.
- `shared` remains the default for existing configs; rotation, status reporting and other stores are follow-ups (PRO-274 to PRO-278).
- Switching an existing Organism to `prefix` needs only a restart: organismd restarts every Node anyway, so each restored App is issued its key as its Node starts, one App at a time, with no separate Roll and no data copied. An App whose key fails the probe keeps organismd's own credentials until the next start, rather than staying down; an App created in `prefix` mode, whose key is stored, never falls back. `bucketPerApp` is refused while any App exists, until a copy-based migration does.
