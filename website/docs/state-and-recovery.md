# State and recovery

An Organism keeps its durable state in one S3-compatible bucket. The host holds caches and a few credentials. If the host is lost, you can start Organism on another machine with the same bucket, configuration and credentials, and it starts every app again. This page explains what is in the bucket, what is not, and how to move.

::Diagram{name="recovery" caption="Keep the bucket and the age identity. The rest can be rebuilt." text="The lost host held app processes and local copies of data already saved in your bucket. The bucket holds the _organism records (apps, code and secrets) and one prefix per app (objects, KV, D1 and R2). On a new host, organismd restores the apps from the bucket, unseals secrets with the age identity from your own backup, and starts the app processes."}

## What the bucket holds

| Location | Contents |
| --- | --- |
| `<app>/` | The app's own data: Durable Objects, KV, D1, R2, queues and workflows |
| `_organism/apps/` | One record per app: its settings and its current commit |
| `_organism/artifacts/` | Built worker code and static assets |
| `_organism/secrets/` | Encrypted secrets for each app |
| `_organism/state/` | Alchemy's state for each stack and stage |
| `_organism/stack-leases/` | Leases held by running deploys |
| `_organism/api-tokens.json` | Hashes of the API tokens |
| `_organism/lease.json` | The lease of the daemon that owns the bucket |

If you give each app its own bucket, the app's data is in that bucket and the `_organism/` records stay in the main one.

workerd writes the app data. Its cluster mode copies each SQLite commit of a Durable Object to the bucket. KV, D1, queues, cron triggers and workflows are built on Durable Objects, so they are stored the same way. R2 objects go directly to the bucket. Organism writes everything under `_organism/`.

## What the bucket does not hold

- **The daemon's configuration file.**
- **The bucket credentials**, and the admin credentials if Organism creates credentials for each app.
- **The secrets identity.** This is the [age](https://age-encryption.org) private key that decrypts app secrets and sensitive Alchemy state.
- **The Tailscale client secret and the public tunnel token**, if you use them.
- **The Tailscale device identity.** It is in the data directory. Without it the host joins your tailnet as a new device, and the old device stays listed until you remove it.
- **Logs.** Organism does not store the console output of your workers. See [Observability](/docs/observability).

> Keep a copy of the secrets identity away from the host. Without it, encrypted secrets and state cannot be read, and an app that has secrets cannot start. Organism cannot recover it.

## One daemon owns the bucket

Two daemons that ran the same apps from one bucket would conflict. Organism prevents this with a **lease**: a small object in the bucket that names the owner and expires unless it is renewed. Every change to it is a conditional write, so only one of two competing daemons can succeed.

With the default `lease.ttlSeconds` of 30:

- The owner renews the lease every 10 seconds.
- If it cannot renew, it kills all of its instances 25 seconds after its last successful renewal began. This is called **fencing**.
- Another daemon can take the lease 5 seconds after it expires, so up to 35 seconds after the last renewal.

The gap between 25 and 35 seconds ensures that the old host has stopped before a new one starts. It depends on the two clocks agreeing within 5 seconds, so run time synchronization on every host.

A daemon that finds the lease held exits with an error. It does not wait as a standby. The NixOS module starts it again after a delay that is longer than the lease. On other systems, configure your service manager to do the same.

There is a second layer inside workerd. Each Durable Object has an owner record in the bucket with a number that rises each time ownership changes. A write from an earlier owner is never acknowledged and never becomes part of the object's data.

## What happens when the daemon starts

1. It checks its configuration, workerd, the sandbox and the credentials.
2. It takes the bucket lease.
3. It reads the app records. It skips a record it cannot read, logs the problem, and still starts the other apps.
4. It starts each app from its last recorded commit, one app at a time, and finishes interrupted deletes.
5. It opens its API.

Because apps start one at a time, an app that is slow to start delays those after it, for up to `rollTimeoutSeconds` each. Deploys are not possible until all have been tried.

After a clean stop, the daemon releases its lease and a new one can start at once. After a crash or a power loss, it must wait for the lease to expire.

## Move to a replacement host

1. **Stop the old daemon** if it still runs. Let it exit by itself, so that it finishes running work and releases the lease. If the host is gone, continue.
2. **Install Organism** on the new host. See [Install](/docs/install).
3. **Restore the configuration, the credentials and the secrets identity.** Keep `bucket`, `region` and `endpoint` the same.
4. **Copy the `tailscale` directory** from the old data directory if you want to keep the same Tailscale device. This step is optional. Never run both copies at once.
5. **Start the daemon and check the apps.**

```sh
organismctl daemon --config organism.jsonc
organismctl status
```

A small configuration looks like this:

```json
{
  "bucket": "my-organism",
  "region": "us-east-1",
  "endpoint": "https://s3.example.com",
  "api": { "listen": "127.0.0.1:8081" },
  "secrets": { "identityFile": "/run/secrets/organism-identity" }
}
```

You do not need to deploy the apps again. Local caches fill as objects are used, so the first requests can be slower.

If the old host was only cut off from the network, it stops its own instances as described above. You do not have to reach it first.

## What you lose with a host

Writes that workerd acknowledged are in the bucket and survive. You lose:

- Requests that were running, and writes that were not yet acknowledged.
- State that a Durable Object kept only in memory.
- Open WebSockets and streams.

## If the bucket is unavailable

The bucket is needed while apps run, not only at startup. During an outage, writes to storage wait or fail. workerd exits after several seconds without access, and Organism kills all instances once its own lease can no longer be renewed. A daemon that loses its lease exits, and has to be started again once the bucket is back.

Organism does not replicate the bucket. If the bucket is lost, the data is lost, so use storage whose durability you trust. It must support conditional writes, and listing must show new objects immediately.

## Backups

There is no backup or export command. To back up one app, copy every object under its `<app>/` prefix, and restore the prefix as a whole. To back up the Organism, copy `_organism/` as well, and keep the secrets identity separately.

A copy made while an app is running is not a snapshot of one moment. Stop the daemon first if you need one.

Do not set lifecycle or expiry rules on the bucket's prefixes. Old objects can still be part of the current data.

## Related pages

- [Guarantees](/docs/guarantees) states the promises precisely.
- [Secrets](/docs/secrets) explains the secrets identity.
- [Configuration](/docs/configuration) lists every key.
