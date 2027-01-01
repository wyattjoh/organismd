# Run the daemon

Use the repository's [devenv](https://devenv.sh/) shell for the pinned Rust toolchain and workerd binary. organismd runs its Instances in a Landlock sandbox by default, which needs Linux with Landlock ABI 9 (Linux 7.1 or newer, with `landlock` among the kernel's LSMs); on any other host, including macOS, set `"sandbox": { "mode": "none" }` (see [Sandbox Instances](sandbox.md)). You need an existing S3 bucket and credentials with permission to read, write, list, and delete objects and to perform conditional writes. Destructive App cleanup also requires strongly consistent LIST and HEAD results after writes and deletes: an empty LIST is how organismd confirms a Prefix is gone, and HEAD confirms each batch makes deletion progress. LIST key ordering is not required. AWS S3 general-purpose buckets and the local SeaweedFS test service provide this; eventually consistent LIST backends cannot safely confirm cleanup. For an S3-compatible store, set `endpoint` and `region` as appropriate; without `endpoint`, organismd uses AWS S3. organismd finds `workerd` on its `PATH` and refuses to start unless it is the release pinned in `src/workerd-version`.

SeaweedFS replaces MinIO as the local test, CI and devenv store. `prefix` storage credentials still support MinIO, AWS S3 and SeaweedFS for home labs and testing, and `bucketPerApp` supports R2.

Create `organism.jsonc` (choose your own bucket and addresses):

```jsonc
{
  "bucket": "my-organism-bucket",
  "region": "us-east-1",
  "api": { "listen": "127.0.0.1:8081" },
  "budget": { "memoryMb": 4096 },
  "secrets": { "identityFile": "/run/secrets/organism-identity" },
  "storageCredentials": { "mode": "prefix", "backend": "aws" },
}
```

`storageCredentials` gives each App's Instances credentials that reach only the App's Prefix; on MinIO or SeaweedFS set `backend` to `minio` or `seaweedfs`, and see [Scope storage credentials](storage-credentials.md) for the admin identity each backend needs. `prefix` mode keeps each App's key encrypted to the age identity in `secrets.identityFile` (from `age-keygen`; a regular file owned by organismd's user, mode 0600 or 0400). A fresh install must choose: with `storageCredentials` unset and no App in its Registry yet, organismd refuses to start, naming `prefix` with each backend, `bucketPerApp` with `r2`, and `shared`.

organismd records the layout of each App's stored data in its Registry record. An App in a layout this organismd can't serve stays stopped: `organismctl status` shows why, its changes and delete answer 409, and nothing of its data is written. Run an organismd that knows the layout; don't edit the record. A delete already under way is finished in any layout organismd knows.

When organismd needs layout 2, it converts each App in layout 1 as it starts, in the background, and then starts the App ([ADR 0033](https://github.com/wyattjoh/organismd/blob/main/docs/adr/0033-convert-stored-data.md)). Meanwhile `startError` says `converting its stored data to layout 2`, and changes answer 409. Stopping organismd is safe: the next start goes on. If a conversion was unfinished, or the delete of the old alarm entries after it, organismd prints `The Bucket lease is not released` as it stops, and neither the next start nor `layout back` succeeds before the lease has run out (35 s by default). A failed request is tried again; stored data that looks wrong is refused, with the object named in `startError`. The first start after an update from an organismd with workerd 1.20261201.1 or earlier converts every App.

`changed during the conversion` means that an old workerd ran on the App meanwhile, and `own.json` is newer than the `leader.json` made from it. After a restart organismd says that the two differ. To repair it, stop organismd, make sure that no workerd runs on the App's data, and copy both files. If `own.json` does not hold `{"retired": …}`, it is the newer record: delete the `leader.json` beside it and start organismd. Repeat this for each object it names.

Before going back to an organismd without the `protect` setting, turn protection off on every protected App (`organismctl app update APP_NAME --protect off`): the older organismd skips their records and neither runs nor lists them.

Likewise, before going back to an organismd without the `storageWarnAtMb` setting, remove it from every App (`organismctl app update APP_NAME --storage-warn-at-mb none`): the older organismd neither runs nor lists an App that has one.

Before going back to an organismd without the `recordRequests` setting, turn recording on again for every App that turned it off (`organismctl app update APP_NAME --record-requests on`): the older organismd skips their records and neither runs nor lists them. The same holds for an App whose [export of Durable Objects](apps.md#export-a-classs-durable-objects) was cut short by a crash, and `layout back` refuses it: start an organismd of a release with that command first, and wait until the App runs. An App with an [unfinished import](apps.md#an-app-held-after-a-failed-import) is skipped and refused alike, and runs only once the import is repeated or discarded. To return to an organismd that needs layout 1, stop organismd, run `organismctl layout back --config <path> --all` (or `--app <name>`) with the newer `organismctl` and organismd's user, config and environment, and then start the older organismd. Without it the older organismd leaves converted Apps stopped; one from before layouts were recorded skips them without showing them. The command refuses while an organismd holds the Bucket lease. It prints a line for each App and exits with 1 if any failed; the others still go back. An App that is `not finished` stays refused by every organismd (`the way back to layout 1 was cut short`) until the command is run again, which goes on from there. After such a run, or a kill, the lease has to run out first (35 s by default). `failed` means that the stored data or the record looks wrong. Nothing of that App was changed, unless an earlier run had begun or the reason says `changed during the conversion`: then it is as unfinished as the others, and something else wrote to its data. Deleted Apps and unfinished deletes are skipped; the newer organismd has to finish a delete. SIGINT and SIGTERM stop it between requests.

`api.listen` enables the TCP API that Alchemy uses; every TCP request needs an API token as its bearer token ([API tokens](api-tokens.md)). The local `organismctl` client uses the API's Unix socket instead (by default under `$XDG_RUNTIME_DIR/organism/`, or under the user's state directory), which is an admin's. Keep tokens and bucket credentials in the environment, not the config file.

Each App's Instance serves it on a loopback port from `portRange` (top level of the config), by default `{ "first": 20000, "last": 29999 }`, and keeps that port across restarts, since the App's Tailscale Service proxies to it. The range splits into blocks of four ports starting at `first`, one block per App: a public and a cluster (peer) port for each of the two Instances a Roll runs side by side, so a Roll alternates the App between its block's two Slots. Keep the range below the kernel's ephemeral range (`sysctl net.ipv4.ip_local_port_range`, by default 32768-60999 on Linux): otherwise an outgoing connection can take an Instance's port as its source port while the Instance is down, and the Service would then reach whatever holds it. Under the sandbox organismd refuses to start with a range that overlaps it. The sandbox also keeps Workers from connecting to any port in the range on any host, not just loopback, so narrow it to what your Apps need (four ports each) and keep it clear of ports your Workers fetch from. The range may not include `api.listen`, and must hold at least one block, and a block for every App; organismd gives an App only a block in which nothing else listens on any of the four ports, so other programs listening in the range use up blocks; when it runs out, creating an App is refused, and an Instance that has to move reports the error in `organismctl status` until a block frees up. A Roll whose Instance finds the other Slot of its App's block taken fails and leaves the old Instance serving. With `tailscale.appMachines` on, an App also takes one address block of four ports for every two of its services, under the same rules ([Join a tailnet](tailscale.md)).

```sh
devenv shell
export AWS_ACCESS_KEY_ID=... AWS_SECRET_ACCESS_KEY=...  # and optionally ORGANISM_API_TOKEN, a break-glass admin token
cargo run -- daemon --config organism.jsonc
```

In another devenv shell, inspect the running Organism:

```sh
cargo run -- status --json
# After deploying an App, inspect its state and logs by name:
cargo run -- app show APP_NAME
curl -H "Authorization: Bearer $ORGANISM_API_TOKEN" "$ORGANISM_URL/apps/APP_NAME/logs?tail=100"
```

The daemon's configuration is global; Alchemy supplies each App's settings. An age identity (`secrets.identityFile`, or `"secrets": {}` with the systemd credential `organism-secrets-identity`) seals App secrets, Redacted State, scoped storage credentials and the copies of App machines' tailnet identities. Remove the retired `secrets.listen` setting from older configs. organismd refuses to start with the identity in `ORGANISM_SECRETS_IDENTITY`. It also refuses the retired `celld` and `containers` sections: move `celld.portRange` to `portRange` and `celld.rollTimeoutSeconds` to `rollTimeoutSeconds`, and remove the rest. See [AGENTS.md](https://github.com/wyattjoh/organismd/blob/main/AGENTS.md) for development-specific behavior and constraints.

organismd checks the identity file before reading it and refuses to start on an unsafe one: `secrets.identityFile` must be a regular file owned by organismd's uid with no group or other bits, and the credential a regular file owned by root or that uid with no other bits (systemd gives it mode 0440 or 0400). Before upgrading a daemon whose `identityFile` is more open, or owned by someone else, `chown` that file to organismd's user, `chmod 600` it and make sure the user can traverse its directory.
