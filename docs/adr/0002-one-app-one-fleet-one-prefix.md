# Isolate Apps as separate celld Fleets under separate bucket Prefixes

A celld Fleet runs exactly one application, and celld has no multi-tenancy. KV, D1 and Queue names are shared across a whole Fleet. The one multi-application seam celld supports is giving each Fleet its own key Prefix in a shared bucket. So each App is its own Fleet: its own Prefix, its own Node processes on auto-assigned loopback ports (one Node per App since [ADR 0010](0010-services-proxy-to-one-node.md)), and its own data directories. One bucket and one set of credentials serve the whole Organism. Credentials weren't isolated between Apps; [ADR 0015](0015-per-app-storage-credentials.md) now gives each App its own, confined to its Prefix, when the operator chooses `prefix` mode.

## Consequences

- The same KV, D1, Queue or R2 resource bound from two Apps holds two independent datasets.
- Shared credentials are the widest gap left by the Landlock Node sandbox ([ADR 0011](0011-landlock-node-sandbox-and-public-endpoint.md)): a Worker that escapes V8 still holds them and can rewrite another App's Deployment in the bucket. [ADR 0015](0015-per-app-storage-credentials.md)'s `prefix` mode closes it.
- The daemon must split the host's resources explicitly. Otherwise every celld process assumes it owns the whole machine: 80% of memory, placement weight equal to the CPU count.

## Amendments

- [ADR 0015](0015-per-app-storage-credentials.md) isolates credentials between Apps: in `prefix` mode each App's Node holds a key that reaches only its Prefix.
- [ADR 0026](0026-per-app-memory-limits-through-cgroups.md) enforces the split under workerd: each App's Ceiling is a cgroup `memory.max` on its Instance, and placement weight is removed.
