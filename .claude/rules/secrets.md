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

Use `secrets::Sealer` (`seal`/`open`, and purpose-separated `derive`/`mac` where needed), shared with the storage-credentials Vault and State (ADR 0017, [State](state.md)). Read one age X25519 identity before taking the Bucket lease, from `secrets.identityFile` or, with an empty `secrets` object, the systemd credential `$CREDENTIALS_DIRECTORY/organism-secrets-identity`. A nonempty binding set without that identity is a 409. Do not use `ORGANISM_SECRETS_IDENTITY`: the daemon refuses it. Keep the file outside the child sandbox's read grants ([Sandbox](sandbox.md)).

Write each set once at `_organism/secrets/<app>/<created>/sets/<id>.age`. The age plaintext includes its object path to prevent copying a set into another slot. Persist only the opaque `secretSet` reference in the Registry, with the accepted Version, Artifact and class keys in the same CAS. Restore from that reference. Keep the prior set until the successor Commit settles and the prior Instance stops. Reconcile abandoned sets under the App's Commit lock, fencing an uncertain Registry CAS before deleting an unreferenced set. App deletion removes its secret namespace after retirement and storage-credential revocation, before deleting the Registry tombstone.

There is no broker listener, separate secret PUT, or App token. This is not a replacement for TCP API tokens, Worker Access credentials or scoped storage credentials. Remove `secrets.listen` from old configs and redeploy secret-bearing Apps from their deployment inputs; an old `{urlVar, tokenVar}` Commit does not supply a native set. Alchemy's binding values are kept in a Redacted State attribute and sent only on Commit; see [Alchemy](alchemy.md).
