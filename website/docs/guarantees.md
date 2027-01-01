# Guarantees

Acknowledged writes survive the loss of a host, and a deploy that does not start leaves the old version serving. An app is unavailable while its host is down.

The durability and delivery promises come from workerd. Those about deploys, isolation and which host runs the apps come from Organism.

## Conditions

These promises hold only if all of these are true:

- **The bucket keeps what it accepts.** Organism adds no copy of its own.
- **The bucket supports conditional writes and strongly consistent reads and lists.**
- **Clocks are synchronized.** Two hosts that use the same bucket must agree within 5 seconds with the default lease.<!-- agents --> workerd also exits if its clock differs from the bucket's by more than about 2 seconds.<!-- /agents -->
- **Nothing else changes the bucket.** This includes manual edits and lifecycle rules, except one that aborts incomplete multipart uploads.
- **You still have the [secrets identity](/docs/secrets),** if you use secrets.

## Durability

**An acknowledged write is in the bucket.** This covers Durable Objects, and D1, KV, queues and workflows, which are built on them. [R2](/docs/r2) writes go directly to the bucket.

It does not cover:

- Writes made with `allowUnconfirmed`, which tells workerd not to wait.
- Values kept only in memory.
- A request that ended with an error or a lost connection. The write may or may not have been stored, so make retries safe to repeat.

**A recorded deploy survives.** A restart on any host starts the last recorded commit.

## Consistency

- **A Durable Object has one owner at a time.** A process that has lost ownership cannot acknowledge a write.
- **[One daemon](/docs/state-and-recovery) runs the apps in a bucket.**
- **All workers of an app change together.** Requests already running during a deploy finish on the old version.
- **KV reads can be briefly cached.** See [KV](/docs/kv).

There is no transaction across two Durable Objects, two databases or two apps. In a stack with several apps, one app can be updated while another fails.

## Delivery of background work

- **Queues deliver at least once.** A message that was being processed when an instance stopped is delivered again and counts as a failed attempt. Without a dead letter queue, a message that uses up its attempts is deleted.
- **Cron triggers run at least once for each occurrence that starts.**<!-- agents --> An occurrence that comes due while the previous run is still busy is skipped.<!-- /agents -->
- **Workflows continue after a restart** from their stored steps. A step that was running can run again.

Write handlers so that a second run does no harm.

## Availability

Each app has one instance on one host. Organism does not run a second copy or move apps to another host by itself.

| Event | What happens |
| --- | --- |
| Normal deploy | One instance serves at every moment. A request at the exact swap can get a 503, and long requests can be cut |
| [Stop-first deploy](/docs/deploys#deploys-that-stop-the-app-first), such as one with D1 migration files | The app is unavailable for a short time |
| Failed deploy | The old version serves. If it had been stopped first, it is started again |
| One app crashes | It restarts after 1 second, or later if it keeps crashing. Its Durable Objects can be unavailable for up to 20 seconds. Other apps continue |
| An app hangs without exiting | After 30 seconds without a passing health check it is [killed and restarted](/docs/resources#cpu), as after a crash |
| The daemon stops or crashes on Linux | All apps stop, until the daemon runs again |
| The host is lost | All apps stop, until you start a daemon on another host |
| The bucket is unreachable for longer than several seconds | Apps stop. They need the bucket back and a running daemon |

<!-- agents -->
A daemon started after a crash waits up to 35 seconds for the old lease to expire. The apps then start one by one.
<!-- /agents -->

<!-- agents -->
## Requests in flight

A deploy or clean shutdown gives a running request only [a second or two](/docs/deploys#requests-during-a-roll). A crash or a lost lease cuts it at once.

A cancelled Durable Object request is not sent again, because it may already have had an effect. The client has to decide whether to retry. Every deploy or restart closes WebSockets, and clients must reconnect.
<!-- /agents -->

## Deploys

- **A new version that does not become ready never receives outside traffic.** Ready means that workerd started, not that your code answers correctly.
- **D1 migrations are not undone.** After a failed deploy, the old code can run against a newer schema.
- **A deploy can report an error after it succeeded.** Run it again. The result is the same.

<!-- agents -->
## Isolation

A crash or a memory limit in one app does not stop another. The apps still share the host's CPU, disk and network, and by default they share the bucket's credentials. See [Security](/docs/security).
<!-- /agents -->

## Not provided

- High availability, a warm standby or automatic failover between hosts.
- Backups, point-in-time restore or an export of a whole app. Only [Durable Objects](/docs/cli#do) can be exported.
<!-- agents -->
- Recovery of a deleted app.
- A health check of your own code, or an automatic rollback when it returns errors.
- Recovery of a lost secrets identity.
<!-- /agents -->
