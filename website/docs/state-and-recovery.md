# State and recovery

Organism keeps its durable state in one S3-compatible bucket. If the host is lost, start Organism on another machine with the same bucket, configuration and credentials, and it starts every app again.

::Diagram{name="recovery" caption="Keep the bucket and the age identity. The rest can be rebuilt." text="The lost host held app processes and local copies of data already saved in your bucket. The bucket holds the _organism records (apps, code and secrets) and one prefix per app (objects, KV, D1 and R2). On a new host, organismd restores the apps from the bucket, unseals secrets with the age identity from your own backup, and starts the app processes."}

## What the bucket holds

| Location | Contents |
| --- | --- |
| `<app>/` | The app's own data: Durable Objects, KV, D1, R2, queues and workflows |
| `_organism/` | Organism's records: app settings, current commits and deploy history, built code and static assets, request metrics, encrypted secrets, Alchemy state, API token hashes and leases |

<!-- agents -->
If you give each app its own bucket, the app's data is in that bucket and the `_organism/` records stay in the main one.
<!-- /agents -->

Do not set lifecycle or expiry rules on the bucket, except one that aborts incomplete multipart uploads. Old objects can still be part of the current data.

## What you must keep yourself

- **The daemon's configuration file.**
- **The bucket credentials**, and the admin credentials if Organism creates credentials for each app.
- **The [secrets identity](/docs/secrets)**, the age private key that decrypts app secrets and sensitive Alchemy state.
- **The Tailscale client secret and the public tunnel token**, if you use them.

> Keep a copy of the secrets identity away from the host. Without it, encrypted secrets and state cannot be read, and an app that has secrets cannot start. Organism cannot recover it.

<!-- agents -->
The host also holds the Tailscale device identity, in the data directory. Without it, the host joins your tailnet as a new device, and the old device stays listed until you remove it. The console output of your workers is not stored anywhere.
<!-- /agents -->

## One daemon owns the bucket

A **lease**, a small object in the bucket that expires unless it is renewed, stops two daemons from running the same apps. Run time synchronization on every host, because the lease depends on the clocks.<!-- agents --> With the default `lease.ttlSeconds` of 30:

- The owner renews the lease every 10 seconds.
- If it cannot renew, it kills all of its instances 25 seconds after its last successful renewal began.
- Another daemon can take the lease up to 35 seconds after the last renewal.

The gap ensures that the old host has stopped before a new one starts. It depends on the two clocks agreeing within 5 seconds, so run time synchronization on every host.<!-- /agents -->

A daemon that finds the lease held exits with an error. It does not wait as a standby. The NixOS module starts it again after a delay that is longer than the lease. On other systems, configure your service manager to do the same.

## When the daemon starts

The daemon takes the lease, then starts each app from its last recorded commit, one at a time.<!-- agents --> An app that is slow to start delays those after it, for up to `rollTimeoutSeconds` each. You cannot deploy until all have been tried. If an app's record cannot be read, the daemon logs the problem and still starts the other apps.<!-- /agents -->

After a clean stop, a new daemon can start at once. After a crash, a power loss or a stop during an unfinished [data conversion](/docs/maintenance#upgrade-the-daemon), it must wait for the lease to expire.

## Move to a replacement host

1. **Stop the old daemon** if it still runs. Let it exit by itself, so that it finishes running work and releases the lease. If the host is gone or cut off from the network, continue. A host that cannot reach the bucket stops its own instances.
2. **[Install Organism](/docs/install)** on the new host.
3. **Restore the configuration, the credentials and the secrets identity.** Keep `bucket`, `region` and `endpoint` the same.
4. **Copy the `tailscale` directory** from the old data directory if you want to keep the same Tailscale device. This step is optional. Never run both copies at once.
5. **Start the daemon and check the apps.**

```sh
organismctl daemon --config organism.jsonc
organismctl status
```

Restarting on the same bucket is tested, but a full move between two machines is not. You do not need to deploy the apps again. The first requests can be slower while local caches fill.

Acknowledged writes survive the loss of a host. You lose running requests, writes that were not yet acknowledged, state that a Durable Object kept only in memory, and open WebSockets and streams.

## If the bucket is unavailable

Apps need the bucket while they run. During an outage, writes to storage wait or fail.<!-- agents --> workerd exits after several seconds without access, and Organism kills all instances once its lease can no longer be renewed. The daemon then exits, and has to be started again once the bucket is back.<!-- /agents -->

Organism does not replicate the bucket. If the bucket is lost, the data is lost, so use storage whose durability you trust. It must support conditional writes, and listing must show new objects immediately.

## Backups

Organism has no backup or export command. [Backups and upgrades](/docs/maintenance) explains what to copy.
