# Limitations

Organism is a good fit when you want the Workers programming model on a machine you control, and can accept that machine as a single point of failure. It isn't a replacement for Cloudflare's network.

| Organism suits | Choose something else for |
| --- | --- |
| Internal tools and homelab services | Services that must survive the loss of a machine without a pause |
| Apps for a household or a team on a private network | Audiences spread around the world |
| Keeping Workers code and data on your own storage | Untrusted or multi-tenant code |
| Small public sites that can tolerate brief outages | Heavy write traffic to one database |

You also need to look after a Linux host, a bucket and their backups.

## Availability

- **There is one active host.** If it is down, its apps are down. Another machine can [take over the bucket](/docs/state-and-recovery), but you must arrange that, and it isn't instant.
- **A crash causes a short outage.** Organism restarts the app, but its Durable Objects, KV and D1 may stay unavailable for about 20 seconds more.
- **Your bucket is a hard dependency.** If it is slow, durable writes are slow. If it is unreachable, they fail, and a long outage stops your apps.
- **Some deploys have a gap.** An app with D1 migration files stops on every deploy. So do [some other changes](/docs/deploys#deploys-that-stop-the-app-first).

## Performance and scale

- **An app's size is limited.** It holds at most 64 workers and 256 MiB of built code, configuration and D1 migrations.
- **An app doesn't scale out.** It can't spread across processes or hosts. Each Durable Object, KV namespace and D1 database is handled by one object, which limits its throughput.
- **There is no edge.** Requests go to your host wherever the user is. There is no built-in CDN, and the Cache API has no cache behind it.
<!-- agents -->
- **CPU time isn't limited.** A busy loop in one app can take CPU time from the others, and blocks its own app until the daemon [restarts it](/docs/resources#cpu), after 30 seconds by default.
<!-- /agents -->
<!-- agents -->
- **[R2 listing](/docs/r2) is slow.** A page holds 100 objects and needs a separate request for each one's metadata.
<!-- /agents -->

## Data

- **There is no backup command.** You [copy the app's part of the bucket](/docs/maintenance#what-to-back-up). Turn on versioning or replication at your storage provider if you need protection from mistakes.
- **Deleting an app deletes its data.** Removing the app's last worker from your stack, or running `alchemy destroy`, does this too. There is no setting to keep the data.
<!-- agents -->
- **Renaming a store creates an empty one.** The old data remains in the bucket, but Organism has no command to move it.
<!-- /agents -->
- **Moving Durable Objects from Cloudflare takes an outage**, and copies only objects whose names you know. Nothing copies them back. See [the steps](/docs/durable-objects#move-objects-from-cloudflare).
- **Apps can't share data.** Put workers that need the same KV namespace, database or R2 bucket in one app by joining them with a service binding, or give one app an HTTP API.<!-- agents --> An app can't connect to another app's local port, so call it at its public hostname, or at its Tailscale address if the host itself is on your tailnet.<!-- /agents --> Joining or splitting apps that are already deployed is refused.
- **D1 migrations only go forward.** A failed deploy restores the old code but not the old schema.

## Security

**Don't use Organism to run code from people you don't trust.** The boundary is between apps, not between the workers in an app. On Linux, each app's process is restricted in what files and ports it can reach, but that isn't a virtual machine. Anyone with administrator access to the host can reach the apps and their data. See [Security](/docs/security).

## Missing features

- Containers, Workers AI, Vectorize, Hyperdrive, Browser Rendering, email and several other products are refused. [Compatibility](/docs/compatibility) has the full list.
- There are no preview deployments, gradual rollouts or percentage splits.
- Next.js, Nuxt and SvelteKit helpers aren't supported.
<!-- agents -->
- Static files don't support range requests.
<!-- /agents -->
- Output from `console.log` isn't yet [captured](/docs/observability).
<!-- agents -->
- A few storage settings, such as R2 `locks` and D1 `readReplication`, are accepted and do nothing.
<!-- /agents -->
- Without [Tailscale](/docs/tailscale) or a [public hostname](/docs/public-hostnames), an app is reachable only from the host itself, unless you run your own proxy.

## Maturity

Organism depends on workerd's cluster mode, which is experimental, and on Alchemy, which hasn't reached a stable release. Pin your versions, read the release notes before upgrading, and test a restore before you store anything you can't lose.
