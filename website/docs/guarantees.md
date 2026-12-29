# Guarantees

This page states what Organism promises, under which conditions, and what it does not promise. In short, acknowledged writes survive the loss of a host, a deploy that does not start leaves the old version serving, and an app is unavailable while its host is down.

Some of these promises come from workerd and some from Organism. Each section says which.

## Conditions

The promises below hold only if all of these are true:

- **The bucket keeps what it accepts.** Organism adds no copy of its own.
- **The bucket supports conditional writes and strongly consistent reads and lists.** Ownership depends on them.
- **Clocks are synchronized.** Two hosts that use the same bucket must agree within 5 seconds with the default lease. workerd also exits if its clock differs from the bucket's by more than about 2 seconds.
- **Nothing else changes the bucket.** This includes lifecycle rules and manual edits.
- **You still have the secrets identity,** if you use secrets.

## Durability

**An acknowledged write to Durable Object storage is in the bucket.** workerd holds back the response of a Durable Object until its storage commit is stored in the bucket and the process is confirmed as the object's owner. D1, KV, queues and workflows are built on Durable Objects and use the same mechanism. [R2](/docs/r2) writes go directly to the bucket.

This does not cover:

- Writes made with `allowUnconfirmed`. You have asked workerd not to wait.
- Values kept only in memory.
- A request that ended with an error or a lost connection. The write may or may not have been stored, so make retries safe to repeat.

**A recorded deploy survives.** Organism writes the new commit to the bucket before it moves traffic. A restart on any host starts the last recorded commit.

## Consistency

**A Durable Object has one owner at a time.** workerd records the owner in the bucket with a number that rises at each change. A process that has lost ownership cannot acknowledge a write.

**One daemon runs the apps in a bucket.** Organism holds a lease and kills its instances before another daemon may take it. The details are in [State and recovery](/docs/state-and-recovery).

**All workers of an app change together.** A request that arrives after a roll sees one version of the whole app. During the roll, requests already running in the old instance finish on the old version.

**KV reads can be briefly cached.** See [KV](/docs/kv) for the exact behaviour.

There is no transaction across two Durable Objects, two databases or two apps. A deploy of a stack with several apps is not atomic either: one app can be updated while another fails.

## Delivery of background work

These rules come from workerd:

- **Queues deliver at least once.** A message that was being processed when an instance stopped is delivered again and counts as a failed attempt. Without a dead letter queue, a message that uses up its attempts is deleted.
- **Cron triggers run at least once for each occurrence that starts.** An occurrence that comes due while the previous run is still busy is skipped.
- **Workflows continue after a restart** from their stored steps. A step that was running can run again.

Write handlers so that a second run does no harm.

## Availability

Each app has one instance on one host. Organism does not run a second copy, balance load across hosts, or move apps to another host by itself.

| Event | What happens |
| --- | --- |
| Normal deploy | One instance serves at every moment. A request at the exact swap can get a 503, and long requests can be cut |
| Deploy of an app with D1 migration files | The app is unavailable while the old instance stops and the SQL runs |
| Rename of a Durable Object class | The app is unavailable while the new instance starts |
| Failed deploy | The old version serves. If it had been stopped first, it is started again |
| One app crashes | It restarts after 1 second, or later if it keeps crashing. Its Durable Objects can be unavailable for up to 20 seconds. Other apps continue |
| An app hangs without exiting | It is reported as not ready. It is not restarted |
| The daemon stops or crashes on Linux | All apps stop, until the daemon runs again |
| The host is lost | All apps stop, until you start a daemon on another host |
| The bucket is unreachable for longer than several seconds | Apps stop. They need the bucket back and a running daemon |

A daemon started after a crash waits for the old lease to expire, up to 35 seconds after its last renewal with the defaults. The apps then start one by one.

If you need an app to stay up when a machine fails, Organism is not enough. Cloudflare runs the same worker code across many machines.

## Requests in flight

Organism does not promise that a running request finishes when its instance stops.

During a roll or a clean shutdown, a Durable Object request has about one second to finish, and other connections have just under two. What remains is cut. During a crash or a lost lease, every running request is cut at once.

workerd does not send a cancelled Durable Object request again, because it may already have had an effect. The client has to decide whether to retry.

WebSockets close when their Durable Object moves. Clients must reconnect.

## Deploys

- **A new version that does not become ready never receives outside traffic.** Ready means that workerd started, not that your code answers correctly.
- **Two deploys of the same stack and stage do not run at the same time.** The second fails and names the first.
- **D1 migrations are not undone.** If the third migration file fails, the first two stay applied and the old code runs against that schema.
- **A deploy can report an error after it succeeded,** for example if the connection was lost at the end. Run it again. The result is the same.

## Isolation

Each app runs in its own process. A crash or a memory limit in one app does not stop another. The apps still share the host's CPU, disk and network, and by default they share the bucket's credentials. See [Security](/docs/security).

## Not provided

- High availability, a warm standby or automatic failover between hosts.
- Backups, point-in-time restore or an export command.
- Recovery of a deleted app.
- A health check of your own code, or an automatic rollback when it returns errors.
- Recovery of a lost secrets identity.

## Related pages

- [Deploys](/docs/deploys) describes each step of a roll.
- [State and recovery](/docs/state-and-recovery) explains how to move to another host.
- [Limitations](/docs/limitations) lists unsupported features.
