# Isolate Apps as separate celld Fleets under separate bucket Prefixes

A celld Fleet runs exactly one application, and celld has no multi-tenancy. KV, D1 and Queue names are shared across a whole Fleet. The one multi-application seam celld supports is giving each Fleet its own key Prefix in a shared bucket. So each App is its own Fleet: its own Prefix, its own Node processes on auto-assigned loopback ports (one Node per App since [ADR 0010](0010-services-proxy-to-one-node.md)), and its own data directories. One bucket and one set of credentials serve the whole Organism. Credentials aren't isolated between Apps; that would need a bucket per App with IAM, which we deferred.

## Consequences

- The same KV, D1, Queue or R2 resource bound from two Apps holds two independent datasets.
- Shared credentials are the widest gap left by the Landlock Node sandbox ([ADR 0011](0011-landlock-node-sandbox-and-public-endpoint.md)): a Worker that escapes V8 still holds them and can rewrite another App's Deployment in the bucket. Per-App S3 credentials are its follow-up.
- The daemon must split the host's resources explicitly. Otherwise every celld process assumes it owns the whole machine: 80% of memory, placement weight equal to the CPU count.
