---
status: superseded by ADR-0023
---

# Run stock celld only; no patches, fork, or upstream work

organism runs the pinned, unmodified celld release and keeps all of its own behavior in organismd, organismctl, and the Alchemy provider. We won't patch or fork celld, and we won't wait on upstream changes. This makes several designs look indirect on purpose: secrets reach Workers through the Entry wrapper instead of a native binding (ADR 0005), and Deployments are written by celld's own `deploy` command instead of by organismd (ADR 0004). When celld lacks a feature, organism works around it or refuses the configuration with a clear error. It never changes celld.

## Consequences

- celld's operator HTTP API (`/state`, `/reload`) is alpha, so organismd checks `celld version` against the pinned version and refuses to start on a mismatch.
- These celld gaps are refused at plan time: Durable Object migrations other than new classes and the Workers binding types celld doesn't support.
- Containers are supported with registry images only. `celld deploy` can build a Dockerfile only from the project directory it deploys, and an Artifact carries no build context, so organismd refuses a Dockerfile rather than building images itself; the image is pushed to a registry the host can pull, and celld pulls, saves, and loads it as it ships. celld's experimental container caveats are recorded as known gaps, not worked around.

Superseded by [ADR 0023](0023-stock-workerd-in-cluster-mode.md): organism runs stock workerd in cluster mode instead of celld.
