# Backups and upgrades

Organism has no backup, restore or rollback command. You back up the bucket and a few files from the host.

## What to back up

- **The whole bucket.** App data is under `<app>/`, and the records needed to run apps are under `_organism/`. You need both. With `bucketPerApp`, also copy each app's own bucket.
- **The age identity file.** Without it, [secrets](/docs/secrets) and other sealed values cannot be recovered. Store it apart from the bucket copy, because the two together reveal every secret.
- **The config file and the daemon's credentials.**

To back up one app, copy its whole prefix and restore it whole. Stop the daemon before you copy. A copy made while apps are running is not guaranteed to be usable.

## Check a restore

**The project has not tested restoring from a backup.** Rehearse it on a spare machine:

1. Copy the backup into a new bucket.
2. Point a config at that bucket, with the same age identity. Leave out `tailscale` and `public`, and set `storageCredentials.mode` to `shared`.
3. Start the daemon, check that `organismctl status` shows every app ready, and read some real data with [`organismctl`](/docs/cli).

> A rehearsal runs your real apps with their real secrets, and cron triggers fire. Block outbound traffic if needed.

These steps do not cover `bucketPerApp`. For a real recovery, keep the original bucket name, endpoint and region, since they identify the Organism.

## Upgrade the daemon

**Every app is offline from the moment the daemon stops until it is restored.** Apps come back one at a time.

1. Back up the bucket.
2. [Install](/docs/install) the new `organismctl` with the exact workerd release it requires.
3. Restart the daemon and check `organismctl status`.

**The release with workerd 1.20261229.1 converts every app's stored data once**, at its first start. An app with 10,000 Durable Objects took about 12 seconds in a local test. An app stays offline until its data is converted. If its data can't be converted, it stays stopped, `organismctl status` shows why, and the other apps start.

After a crash, the next daemon waits up to 35 seconds by default for the bucket's lock to expire. To downgrade, see [Go back to an earlier release](#go-back-to-an-earlier-release). If a release also changes the Alchemy provider, upgrade the daemon first.

## Go back to an earlier release

A newer release can convert your apps' stored data to a layout that an earlier one cannot read. Convert it back first:

1. If the earlier release has no [request recording](/docs/observability#request-metrics) setting, turn recording back on for every app that turned it off (`organismctl app update <app> --record-requests on`, and in its stack): the earlier daemon neither runs nor lists an app that has it off.
2. Back up the bucket.
3. Check that `organismctl status` shows no app stopped for an [export or import](/docs/cli#do), since an earlier daemon neither runs nor lists such an app. [Repeat or discard](/docs/cli#if-an-import-fails) an import that failed. Then stop the daemon.
4. Run the **newer** `organismctl`, with the daemon's user and environment:

   ```sh
   organismctl layout back --config /etc/organism/organism.jsonc --all
   ```

5. If an app is `not finished`, wait 35 seconds and run the command again.
6. Install the earlier release, with the exact workerd it requires, and start its daemon.

If you skip step 4, the earlier daemon leaves the converted apps stopped. Their data stays as it is, so you can still stop the daemon and run the command.

## Move to another host

[State and recovery](/docs/state-and-recovery#move-to-a-replacement-host) has the steps.

## Undo a bad deploy

A [failed deploy](/docs/deploys) leaves the previous version in place. To undo one that succeeded, deploy the earlier source again:

```sh
git switch --detach <last-good-commit>
bun install --frozen-lockfile
bunx --bun alchemy deploy --stage prod
```

This changes code, not data:

- D1 migrations are not undone, so the old code runs against the new schema.
- Data the bad version wrote stays.
- Durable Object renames are not reversed. Declare a rename back.
- Secrets come from your current environment.
- A deleted app's data is gone unless you have a backup.
