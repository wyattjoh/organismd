# Sealed State and rotating secrets

A Commit carries each Worker's **App secrets** by script and binding name (`POST /apps/{name}/commit`): text, JSON and `cryptoKey` values (the last from raw or JWK key material). They become native `text`, `json` and `cryptoKey` bindings in the App Config, which a Worker reads from its `env`, including in a Durable Object constructor. organismd stores an immutable age-encrypted set and records only its opaque reference in the App Registry; the generated Config reaches the Instance through stdin. The values never become part of an Artifact or the Version. There is no broker, App token, `PUT /apps/{name}/secrets` or wrapper env view; redeploy older Apps with their secrets from the deployment inputs.

organismd seals every Redacted value in the Alchemy State it keeps (including a Worker's native binding values) with the secrets identity, so the bucket and its backups never hold them in plaintext ([ADR 0017](https://github.com/wyattjoh/organismd/blob/main/docs/adr/0017-seal-redacted-values-in-alchemy-state.md)). The identity therefore protects State too: keep its backup, since without it reads and deploys of stacks with secrets fail. An Organism without a `secrets` section refuses State holding a Redacted value.

After upgrading from a release that stored them in plaintext:

1. Deploy organismd. In the background it reseals the existing State in place; `organismctl status` shows `State reseal: running`, then `done`.
2. Run `organismctl status --json` and read `stateReseal.rotate`: each stack and stage, its Apps, and the names of the secrets that sat in plaintext.
3. Rotate each listed secret at its source (Doppler, `.env`, …) and run `alchemy deploy`; the entry clears once the stage no longer holds the old value. Rotate the daemon's `ORGANISM_API_TOKEN` too if a console was ever deployed with it. The first deploy of each Worker with secrets after upgrading updates it once, since its secrets digest is now keyed.
4. Once a backup taken after the reseal is verified, forget the backup snapshots taken before it, and compact the storage (for SeaweedFS, `volume.vacuum`) so overwritten objects are gone.
