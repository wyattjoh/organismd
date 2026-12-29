# Limitations

Organism is a good fit when you want the Workers programming model on a machine you control, and can accept that machine as a single point of failure. It isn't a replacement for Cloudflare's network. This page lists what should affect your decision.

## Availability

**There is one active host.** One Organism runs per bucket, and each app has one running process. Two processes overlap only during a deploy. If the host is down, its apps are down. Another machine can take over the bucket, but you must arrange that, and it isn't instant. See [state and recovery](/docs/state-and-recovery).

**A crash causes a short outage.** Organism restarts a crashed app. Its Durable Objects, KV and D1 may stay unavailable for about 20 seconds more, until the old process's claim on them expires. A clean stop hands them over without that wait.

**Your bucket is a hard dependency.** A durable write waits for the bucket. If the bucket is slow, writes are slow. If it is unreachable, they fail. The bucket must support conditional writes and strongly consistent listing.

**Some deploys have a gap.** Most deploys start the new version beside the old one. An app with D1 migration files stops the old version first, on every deploy. So do some Durable Object renames and moves.

## Performance and scale

**An app doesn't scale out.** It can't spread across processes or hosts. Each Durable Object, KV namespace and D1 database is handled by one object, which limits its throughput.

**There is no edge.** Requests go to your host wherever the user is. There is no built-in CDN, and the Cache API has no cache behind it.

**CPU time isn't limited.** Organism limits each app's memory, but a busy loop in one app can take CPU time from the others. Use one Organism for workloads that trust each other to behave.

**R2 listing is slow.** A page holds 100 objects and needs a separate request for each one's metadata.

## Data

**There is no backup or export command.** KV and D1 have operator commands for reading and writing, and R2 objects can be copied with S3 tools. Whole-app backup means copying the app's part of the bucket. Turn on versioning or replication at your storage provider if you need protection from mistakes.

**Deleting an app deletes its data.** Removing the app's last worker from your stack, or running `alchemy destroy`, removes its Durable Objects, KV, D1 and R2 objects. There is no setting to keep them.

**Renaming a store creates an empty one.** The old data remains in the bucket, but Organism has no command to move it.

**Data doesn't move between apps.** Two apps can't share a KV namespace, database or R2 bucket. Put workers that need the same data in one app by joining them with a service binding, or give one app an HTTP API. Joining or splitting apps that are already deployed is refused.

**D1 migrations only go forward.** A failed deploy restores the old code but not the old schema.

## Security

**The boundary is between apps, not between workers.** All workers of an app run in one process with one set of storage credentials. On Linux, each app's process is restricted in what files and ports it can reach. That isn't a virtual machine, and workerd on its own isn't meant to contain hostile code. Don't use Organism to run code from people you don't trust. See [security](/docs/security).

**The host is trusted.** Anyone with administrator access to it can reach the apps and their data.

## Missing features

- Containers, Workers AI, Vectorize, Hyperdrive, Browser Rendering, email and several other products are refused. [Compatibility](/docs/compatibility) has the full list.
- There are no preview deployments, gradual rollouts or percentage splits.
- Next.js, Nuxt and SvelteKit helpers aren't supported.
- Static files don't support range requests.
- Output from `console.log` isn't yet captured into Organism's log view. See [observability](/docs/observability).
- A few storage settings, such as R2 `locks` and D1 `readReplication`, are accepted and do nothing.
- Without [Tailscale](/docs/tailscale) or a [public hostname](/docs/public-hostnames), an app is reachable only from the host itself, unless you run your own proxy.

## Maturity

Organism depends on two things that are still changing. It uses workerd's cluster mode, which is experimental, to keep Durable Object data in a bucket. It also uses Alchemy, which hasn't reached a stable release. Pin your versions, read the release notes before upgrading, and test a restore before you store anything you can't lose.

## Should you use it?

| Organism suits | Choose something else for |
| --- | --- |
| Internal tools and homelab services | Services that must survive the loss of a machine without a pause |
| Apps for a household or a team on a private network | Audiences spread around the world |
| Keeping Workers code and data on your own storage | Untrusted or multi-tenant code |
| Small public sites that can tolerate brief outages | Heavy write traffic to one database |
