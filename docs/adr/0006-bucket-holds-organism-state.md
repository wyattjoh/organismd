# Keep the Registry, Alchemy state, and secrets in the bucket under `_organism/`

The Registry, staged Artifacts, Brokered secrets, and Alchemy stack state (`Organism.state()`) all live in the Organism's bucket under a reserved `_organism/` prefix. `_` can't appear in an App name, so it never collides with an App's Prefix. A fresh host pointed at the bucket can rebuild the whole Organism, and the bucket stays the single durable store, as it already is for celld. A Bucket lease written with conditional writes keeps two daemons from running the same Apps. A Stack lease with a TTL per stack and stage keeps concurrent Alchemy deploys, say from a laptop and from CI, from interleaving state writes.

## Considered Options

- **A daemon-local state file.** Simpler, but lost with the host.
- **Letting users choose any Alchemy state store.** Would push shared-state setup onto every stack.
