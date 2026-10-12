---
status: superseded by ADR-0013
---

# Deploy only through Alchemy, by swapping providers for the Cloudflare resource types

Alchemy is the only way to deploy to an Organism. `Organism.providers()` supplies providers for Alchemy's existing `Cloudflare.Worker`, KV, D1, Queue and R2 types, so user code and Alchemy's stock binding layers stay unchanged, and a stack targets Cloudflare or an Organism by swapping one line. `Organism.App` is our own resource type and carries the organism-only settings: Hosts, Node count, memory, and env passthrough. A Worker is staged as an Artifact, and its App Commits it. Because the dependency runs Worker → App, there's no cycle.

## Considered Options

- **Imitate the Cloudflare API inside organismd.** Rejected: Alchemy ignores a custom API base URL, and Worker plus data resources touch about 45–55 endpoints that we'd have to reproduce faithfully, including their error codes.
- **Our own `Organism.Worker` platform and binding layers.** Rejected: more code to write, and user code would have to change for no gain.
- **Keeping `organismctl deploy` for plain wrangler projects.** Dropped for v1.

## Consequences

- One stack can't mix real Cloudflare resources with Organism ones, because Alchemy registers one provider per resource type.
- Worker attributes like `accountId` and `url` are synthetic. The App exposes the real URLs.
- `alchemy dev` uses Alchemy's stock local workerd provider, not an Organism, and its state is Alchemy's local store, so it needs no Organism credentials, profile, or organismd.
- `alchemy dev` still resolves Cloudflare auth to get an account id, so it needs placeholder `CLOUDFLARE_ACCOUNT_ID` (32 hex) and `CLOUDFLARE_API_TOKEN` values, or a Cloudflare profile, even though nothing reaches Cloudflare.

Superseded by [ADR 0013](0013-worker-is-the-deploy-unit.md): `Organism.App` is removed, the Worker is the deploy unit, and its attributes, such as `url`, are real.
