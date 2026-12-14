---
status: superseded by ADR-0028
---

# Broker secrets through organismd and inject them with an Entry wrapper

Superseded by [ADR 0028](0028-secrets-are-bindings-in-the-app-config.md).

celld has no secret binding, and a Worker can't see its Node's process environment. So the provider removes every `secret_text` value from the Deployment and sends it to organismd. organismd stores it age-encrypted under `_organism/secrets/<app>`, with the key held only by the daemon. The Deployment carries just the organismd URL and a revocable App token as plain vars. On an isolate's first event, the Entry wrapper fetches the secrets once, caches them, and merges them into `env` before user handlers run. Structured (`json`) env values ride the same wrapper as JSON strings. The wrapper's runtime dependency on the daemon adds no new failure mode, because Nodes already stop when organismd stops.

## Considered Options

- **Plaintext vars in the bucket.** Secrets would persist in every immutable Deployment, and rotation would never remove old copies.
- **Encrypted vars decrypted by celld.** Needs a celld patch, which ADR 0001 rules out.
- **An explicit `Organism.Secret` binding.** User code would differ from Cloudflare.
- **sops.** sops is a storage format and doesn't deliver anything. Alchemy is already the source of secret values, so plain age suffices.

## Consequences

- A Durable Object constructor runs before any await, so it can't read Brokered secrets. Wrapped Durable Object methods can, and constructor-time reads fail with a clear error.
- Rotating a secret changes the Alchemy input, so it redeploys the Worker.
- [ADR 0018](0018-workers-tag-their-console-output.md) amends this one: every Worker gets the generated entry, which tags its console output with its script name. The env view, the secret fetch and the Durable Object wrapping still apply only to a Worker with Brokered secrets or `json` env values.
