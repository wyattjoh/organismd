---
status: accepted
supersedes: 0005
---

# Secrets are bindings in the App Config

_Amends [ADR 0017](0017-seal-redacted-values-in-alchemy-state.md)._

An App secret is a native `text`, `json` or `cryptoKey` binding in the generated App Config ([ADR 0027](0027-commit-rolls-the-app-config.md)). Stock workerd injects it into `env`, so nothing between organismd and the Worker brokers it. This supersedes [ADR 0005](0005-brokered-secrets-entry-wrapper.md): the secret broker, App tokens, `PUT /apps/{name}/secrets` and the Entry wrapper's env view are removed. [ADR 0018](0018-workers-tag-their-console-output.md) keeps the wrapper for the console tag only.

The Commit carries the values for each Worker's `secret_text`, `json` and `secret_key` bindings. organismd seals them under the secrets identity as one immutable set at `_organism/secrets/<app>/<created>/`, which the App's Registry record names. The previous set is kept until the next Commit settles, so a failed Roll or a restore can still read the set its Registry record names. A set is never edited: rotating a secret changes the Commit's input and so makes a new set and a Roll.

The App Config is encoded from the Registry record, the content-addressed Artifacts and the named set at every Instance start. A secret value is written into the Config only on its way to workerd's stdin. The Config's content hash, the Version, is computed with every secret value blanked (empty text, `null` JSON, empty raw key), keeping the binding's kind and name. A secret change alone therefore doesn't change Version, but it still Rolls the App because the Commit's deployed inputs change.

## Considered Options

- **Keep the broker and Entry wrapper.** Workerd binds secrets natively, so the daemon fetch, App token and env view would be machinery for nothing, and a Durable Object constructor could not read them.
- **Plaintext bindings stored in the bucket.** Persists secrets in every set and Registry record. Sealing keeps the bucket free of plaintext, as [ADR 0017](0017-seal-redacted-values-in-alchemy-state.md) does for State.
- **Hashing secret values into Version.** Would leak guessable digests of low-entropy secrets and make Version depend on values organismd never shows.

## Consequences

- A Durable Object constructor can read its secrets, since they are in `env` like any other binding. The constructor-time limit of ADR 0005 is gone.
- A secret binding's type follows the Alchemy binding item: `secret_text` becomes `text`, `json` stays `json`, `secret_key` becomes `cryptoKey` (raw bytes or JWK, algorithm, extractable, usages).
- Losing the secrets identity makes the sets and sealed State unreadable, as it did for Brokered secrets. Its backup remains the remedy.
- A Worker's Artifact carries no secret value, so Version and Artifact digests don't depend on one.
- Storage credentials sit beside the sets as `storage-credentials.age` ([ADR 0015](0015-per-app-storage-credentials.md)); their rotation under workerd is pending (ORG-195).
