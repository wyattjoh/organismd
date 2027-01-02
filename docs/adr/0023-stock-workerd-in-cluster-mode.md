---
status: accepted
---

# Run stock workerd in cluster mode, one instance per App

_Amends [ADR 0018](0018-workers-tag-their-console-output.md): the Entry wrapper only applies the console tag._

_Amended by [ADR 0035](0035-app-machines.md) (2026-12-31): on Linux organism runs its own build of the release with one patch, for TLS in `connect()` behind the Outbound filter._

_Amended by [ADR 0039](0039-loopback-storage-endpoint.md): workerd keeps its cluster state through organismd's loopback endpoint._

Replace celld with the pinned, unmodified workerd release, running each App as its own one-instance workerd cluster whose bucket is the App's Prefix. This supersedes [ADR 0001](0001-stock-celld-only.md): organism still keeps all of its own behavior in organismd, organismctl, and the Alchemy provider, and still won't patch or fork its runtime or wait on upstream changes.

workerd's cluster mode (`Config.cluster`, behind `--experimental`) stores Durable Objects in the bucket with leases, ownership epochs and a handoff on SIGTERM, so [ADR 0006](0006-bucket-holds-organism-state.md)'s rule that the bucket holds all state carries over. Plain `localDisk` storage would keep an App's data on one host's disk, so it is not an option. Depending on an experimental mode is accepted.

## Considered Options

- **Keep celld.** Rejected: the migration is the point of this decision.
- **workerd with `localDisk` only.** Rejected: host loss would lose data, and a Roll's two Instances can't share a disk safely.
- **One workerd process for every App.** Rejected: a deployment runs with the authority of the whole process, so Apps sharing a process would share a trust boundary ([ADR 0019](0019-app-workers-share-one-trust-boundary.md) draws it at the App).
- **Publish through `workerd deploy` and its catalog.** Rejected: deployments can't yet carry KV, crons, queues, workflows, D1 or assets, and its wrangler path rejects R2 and service bindings. organismd generates each App's whole Config itself.

## Consequences

- workerd reads its config only at startup, so every Commit is a Roll: a new Instance beside the old one, then SIGTERM to the old Instance, which hands its objects over. This revisits [ADR 0004](0004-commit-via-celld-deploy.md).
- An Instance killed without SIGTERM leaves its objects, including existing Workflow instances, unavailable until its 20-second ownership lease expires. The replacement Instance's `/ready` says it can serve; it does not say that actors owned by the old Instance are reachable. The Workflow Stack test verifies recovery within a single budget from SIGKILL by reading the original instance's status before sending its pending event once. This does not promise immediate actor availability or make retrying event writes safe.
- organismd builds what workerd lacks: an R2 service over the App's Prefix, D1 migrations ([ADR 0020](0020-d1-migrations-at-commit.md)), and Instance status in place of celld's `/state`. Open-source workerd enforces no CPU or memory limits, so those come from the host.
- workerd is not a hardened sandbox; the Landlock sandbox ([ADR 0011](0011-landlock-node-sandbox-and-public-endpoint.md)) stays.
- Containers are dropped. workerd documents its Docker support as for local development only.
- App Workers get an explicit `__organism-network` service as `globalOutbound`, allowing `public`, `private` and `local` networks (loopback and private ranges, including the tailnet) with the browser CAs trusted for TLS, instead of workerd's public-only default. This matches what celld allowed (INFRA-456, 2026-12-14); Landlock and the sandbox grants remain the boundary between Apps and the API. Built-in services with their own restricted `globalOutbound`, such as the R2 proxy ([ADR 0024](0024-r2-via-s3-proxy-worker.md)), keep it. Link-local and cloud instance metadata addresses (`169.254.0.0/16`, `fe80::/10`, AWS's IPv6 `fd00:ec2::254/128`, Alibaba's `100.100.100.200/32`, Google Cloud's IPv6 `fd20:ce::254/128`, Azure's `168.63.129.16/32`, Oracle Cloud's IPv6 `fd00:c1::a9fe:a9fe/128` and Scaleway's `fd00:42::42/128`; IPv4-mapped forms are matched against the IPv4 ranges by workerd) are always denied through the service's `deny` list, regardless of `sandbox.mode` (decision 2026-12-14). Every App Config Version changed once more.
- Known limitations of the provider release (INFRA-455, accepted 2026-12-14): stock workerd's native Assets answers a Range request with 200 and the full body, not 206 (INFRA-482); native Worker log capture is not yet safe, so the ADR 0018 tag is produced but not ingested (INFRA-483); stock Alchemy's `plan --detailed` can display SecretKey material, so avoid it for stacks using those bindings (INFRA-466). Tests pin each as an expected failure that fails loudly once lifted.
- Existing celld data is not converted in place: workerd refuses a disk already holding Durable Objects, and its storage format and object IDs differ. Exporting from celld and re-importing is the last step of the migration.
