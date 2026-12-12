---
status: accepted
---

# Run stock workerd in cluster mode, one instance per App

Replace celld with the pinned, unmodified workerd release, running each App as its own one-instance workerd cluster whose bucket is the App's Prefix. This supersedes [ADR 0001](0001-stock-celld-only.md): organism still keeps all of its own behavior in organismd, organismctl, and the Alchemy provider, and still won't patch or fork its runtime or wait on upstream changes.

workerd's cluster mode (`Config.cluster`, behind `--experimental`) stores Durable Objects in the bucket with leases, ownership epochs and a handoff on SIGTERM, so [ADR 0006](0006-bucket-holds-organism-state.md)'s rule that the bucket holds all state carries over. Plain `localDisk` storage would keep an App's data on one host's disk, so it is not an option. Depending on an experimental mode is accepted.

## Considered Options

- **Keep celld.** Rejected: the migration is the point of this decision.
- **workerd with `localDisk` only.** Rejected: host loss would lose data, and a Roll's two Nodes can't share a disk safely.
- **One workerd process for every App.** Rejected: a deployment runs with the authority of the whole process, so Apps sharing a process would share a trust boundary ([ADR 0019](0019-app-workers-share-one-trust-boundary.md) draws it at the App).
- **Publish through `workerd deploy` and its catalog.** Rejected: deployments can't yet carry KV, crons, queues, workflows, D1 or assets, and its wrangler path rejects R2 and service bindings. organismd generates each App's whole Config itself.

## Consequences

- workerd reads its config only at startup, so every Commit is a Roll: a new Node beside the old one, then SIGTERM to the old Node, which hands its objects over. This revisits [ADR 0004](0004-commit-via-celld-deploy.md).
- A Node killed without SIGTERM leaves its objects, including existing Workflow instances, unavailable until its 20-second ownership lease expires. The replacement Node's `/ready` says it can serve; it does not say that actors owned by the old Node are reachable. The Workflow Stack test verifies recovery within a single budget from SIGKILL by reading the original instance's status before sending its pending event once. This does not promise immediate actor availability or make retrying event writes safe.
- organismd builds what workerd lacks: an R2 service over the App's Prefix, D1 migrations ([ADR 0020](0020-d1-migrations-at-commit.md)), and Node status in place of celld's `/state`. Open-source workerd enforces no CPU or memory limits, so those come from the host.
- workerd is not a hardened sandbox; the Landlock sandbox ([ADR 0011](0011-landlock-node-sandbox-and-public-endpoint.md)) stays.
- Containers are dropped. workerd documents its Docker support as for local development only.
- Existing celld data is not converted in place: workerd refuses a disk already holding Durable Objects, and its storage format and object IDs differ. Exporting from celld and re-importing is the last step of the migration.
