---
status: superseded by ADR-0027
---

# Commit Deployments by running `celld deploy` on a generated wrangler.json

Superseded by [ADR 0027](0027-commit-rolls-the-app-config.md).

To Commit, organismd generates a `wrangler.json` with `no_bundle: true` and bindings translated to celld's keys. It runs the pinned `celld deploy --json` against the App's Prefix, then calls `POST /reload` on each Node. The alternative was writing celld's bucket layout (manifest, asset index, Version hash, pointer order) natively. That would mean owning a copy of an internal format and tracking it every release, which ADR 0001's strict compatibility rules out.

## Consequences

- celld's `no_bundle` path accepts exactly one JavaScript module plus wasm files. So the provider does its own build with Alchemy's public `Bundle.build` and rolldown plugins, inlines dynamic imports, and fails the plan if the output still splits into chunks.
- Static assets come nearly free, because `celld deploy` builds the asset index.
- Crons and queue consumers are folded into the generated config, not managed as separate API objects.
