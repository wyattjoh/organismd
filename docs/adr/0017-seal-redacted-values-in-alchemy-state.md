---
status: accepted
---

# Seal Redacted values in Alchemy State with the secrets identity

Alchemy's state encoding persists every `Redacted` value as plaintext (`{"__redacted__": …}`). A Worker's Brokered secrets therefore sat in its props, its `secrets` attribute and its binding data (a `secret_text` item). The State service ([ADR 0006](0006-bucket-holds-organism-state.md)) then copied them into every later journal snapshot of the stage. In `shared` storage mode every App's Node can read `_organism/`, and backups keep the bucket for months.

So organismd now seals each sensitive subtree of a State value before any State object is written: shadows, baselines, journal snapshots and outputs. A subtree is sensitive when it is one of:

- an object whose only key is `__redacted__`;
- Effect's `{"_tag": "Redacted", "value"}`;
- the `text` of a `secret_text` binding item;
- the `keyBase64` or `keyJwk` of a `secret_key` binding item.

It is sealed with the secret broker's age identity ([ADR 0005](0005-brokered-secrets-entry-wrapper.md)). The envelope `{"__organism_sealed__": {"v": 1, "age"}}` binds, inside the ciphertext, the stack, stage, State key and JSON path the subtree belongs to. The State API opens it before answering, so Alchemy reads back exactly what it wrote, and `Organism.state()` and older provider releases need no change. Opening refuses a ciphertext whose binding differs, so a sealed value copied anywhere else never opens there.

A State write that carries a sensitive subtree on an Organism without a secrets identity is refused with 409. So is any write holding the envelope key, with 400.

Every sealed subtree carries the whole path it belongs to, so a small body could otherwise expand many times over when it is sealed. A State write is therefore held to fixed limits and refused with 400 past them: 64 levels of nesting, 1,000 sensitive subtrees, and 4 KiB for the path of anything in it. The nesting limit also keeps the stage readable, because a snapshot wraps the value deeper than the write did. The Stack lease is checked before the value is sealed, and again when the write commits. State stored before these limits is still resealed, copied and opened. The envelope is unchanged.

Existing State is resealed in place by a background pass. The pass runs after the Registry is restored, one stack at a time under the stack's gate, and rewrites objects with conditional writes. It never deletes a key, so the State service's fencing never meets an absent key. When a pass completes it writes `_organism/state-reseal.json`, and later starts skip the pass. The pass also keeps a rotation report at `_organism/state-reseal-report.json`. For each stack and stage it holds the names of the secrets found in plaintext, with HMAC fingerprints of their values under a key derived from the identity. It never holds a value. `GET /status` reports the report as `stateReseal`, with the Apps each stack and stage manages, and `organismctl status` summarizes it. A name leaves the report once the stage's accepted State no longer holds any of its leaked values, which is what rotating the secret and deploying does.

The digests of secrets that Alchemy records (a Worker's `hash.input`, an App's `organism.secrets`) were bare SHA-256, guessable offline for a low-entropy secret. They are now HMAC-SHA256 under a key organismd derives with HKDF from the identity for each stack and stage. The key is never stored. It is served by `GET /state/stacks/{stack}/stages/{stage}/digest-key` only to a request presenting that stage's live Stack lease. Under the scoped API tokens of [ADR 0016](0016-scoped-api-tokens.md) the route is `Deployers` in `access::ROUTES` and sits behind the `stage_in_scope` layer like every State route naming a stage. An admin reaches it, and so does a deploy token whose Scope holds the stack and stage, and only for that stack and stage. An observer is refused with 403.

_Amended by [ADR 0028](0028-secrets-are-bindings-in-the-app-config.md) (2026-12-14): the broker is gone, but the age secrets identity stays. It still seals State, and it now also seals each Commit's App secret set. "Brokered secrets" below reads as App secrets._

## Considered Options

- **Digest-only `secrets` attribute in the provider.** Covers only the provider's own attribute. The engine still persists the props and binding data, and the Committing root reads its members' secrets back from State.
- **Client-side encryption in `Organism.state()`.** Opening needs the identity, which only the daemon holds.
- **Encrypting whole State values.** Hides what the State service itself reads (`status` for replacements), and makes the bucket opaque to operators for no further gain.
- **Deleting old journal snapshots and baselines.** Breaks the State service's rule that no State path becomes absent.
- **Resealing at startup before serving.** Simpler, but startup time would grow with the journal, which keeps every State write ever made.

## Consequences

- Losing the secrets identity now also makes sealed State unreadable. Reads, deploys and destroys of affected stacks fail with 500, naming the missing identity, until it is restored from its backup, as for Brokered secrets.
- An Organism without a secret broker can't hold Redacted State. No such stack can Commit anyway.
- Rotating a secret is the only remedy for copies outside the bucket: backups taken before the reseal, and overwritten objects the storage keeps until compaction. The report lists what to rotate.
- After upgrading, the first deploy of each Worker with secrets plans an update, because its keyed digest differs from the bare one recorded. It stores the secrets again and Commits the App once.
- A sealed value replayed at the very place it was sealed still opens. It yields that owner's earlier value, never another's.
