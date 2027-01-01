---
paths:
  - "src/secrets.rs"
  - "src/secrets/**"
  - "src/supervisor/commit.rs"
  - "src/supervisor/commit/workerd*.rs"
  - "src/workerd/config/secret_bindings.rs"
  - "packages/alchemy/src/{client,commit,env,runtime}.ts"
  - "packages/alchemy/test/stack/secrets.test.ts"
  - "tests/workerd_activation.rs"
---

# Secrets

Carry native bindings only in Commit (`POST /apps/{name}/commit`), keyed by Worker script and binding name. For example, `{"secrets":{"api":{"TOKEN":{"type":"secret_text","text":"synthetic"}}}}` binds `TOKEN` as workerd `text`. A `json` entry has `json`; a `secret_key` entry has exactly one of `keyBase64` or `keyJwk`, an `algorithm`, `usages`, and optional `extractable`. Keep values out of staged Artifacts, public views, Config Versions and diagnostics. The generated Config reaches the candidate through stdin; do not persist its confidential bytes. Workers read workerd's native `env`, including in a Durable Object constructor. Do not add an env view or a fetch for secrets.

Use `secrets::Sealer` (`seal`/`open`, and purpose-separated `derive`/`mac` where needed), shared with the storage-credentials Vault, State (ADR 0017, [State](state.md)) and the copies of App machines' identities (`_organism/machines/`, outside this namespace because a delete needs them after it has emptied this one; [Tailscale](tailscale.md)). Read one age X25519 identity before taking the Bucket lease, from `secrets.identityFile` or, with an empty `secrets` object, the systemd credential `$CREDENTIALS_DIRECTORY/organism-secrets-identity`. A nonempty binding set without that identity is a 409. `read_identity` checks the file before reading it, by where its path came from, never by what it looks like: `identityFile` through `check_private_file` (regular, organismd's uid, no `0o077`), the credential regular, owned by root or organismd's uid, with no `0o007` (systemd's ACL shows as group bits). A refused `identityFile` never falls back to the credential. Do not use `ORGANISM_SECRETS_IDENTITY`: the daemon refuses it. Keep the file outside the child sandbox's read grants ([Sandbox](sandbox.md)).

Write each set once at `_organism/secrets/<app>/<created>/sets/<id>.age`. The age plaintext includes its object path to prevent copying a set into another slot. Persist only the opaque `secretSet` reference in the Registry, with the accepted Version, Artifact and class keys in the same CAS. Stage before launching an Instance. Restore opens only the recorded reference, including when restarting the predecessor after a refused stop-first Roll. Keep the App's `roll_lock` through Registry settlement, ingress cutover, and Instance reap; keep the predecessor's set until that reap even after the successor has been acknowledged. On failure reap the rejected candidate first, and discard its set only if Registry repair has settled or publication never started. An accepted or possibly accepted set must remain readable across daemon restart. Sweep the secrets namespace throughout the Bucket lease: a staged PUT can land after an empty scan or after App deletion. For the current incarnation, reconcile under the same `roll_lock`, fencing an uncertain Registry CAS before deleting an unreferenced set. For retired incarnations require Registry evidence that the incarnation can no longer become live. App deletion removes its secret namespace after retirement and storage-credential revocation, before the Registry tombstone is finalized.

There is no broker listener, separate secret PUT, or App token. This is not a replacement for TCP API tokens, Worker Access credentials or scoped storage credentials. Remove `secrets.listen` from old configs and redeploy secret-bearing Apps from their deployment inputs; an old `{urlVar, tokenVar}` Commit does not supply a native set. Alchemy's text, JSON and raw/JWK SecretKey bindings are kept in a Redacted State attribute and sent only on Commit; see [Alchemy](alchemy.md). Alchemy unwraps SecretKey material in Worker props too, so State seals the stock prop shape as well as the lowered binding item. Never pass a Redacted build input to a Website even if its name has a usually-public prefix.
