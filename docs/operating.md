# Operate an Organism

## Run an Organism

Use the repository's [devenv](https://devenv.sh/) shell for the pinned Rust toolchain and workerd binary. organismd runs its Instances in a Landlock sandbox by default, which needs Linux with Landlock ABI 9 (Linux 7.1 or newer, with `landlock` among the kernel's LSMs); on any other host, including macOS, set `"sandbox": { "mode": "none" }` (see [Sandbox Instances](#sandbox-instances)). You need an existing S3 bucket and credentials with permission to read, write, list, and delete objects and to perform conditional writes. Destructive App cleanup also requires strongly consistent LIST and HEAD results after writes and deletes: an empty LIST is how organismd confirms a Prefix is gone, and HEAD confirms each batch makes deletion progress. LIST key ordering is not required. AWS S3 general-purpose buckets and the local SeaweedFS test service provide this; eventually consistent LIST backends cannot safely confirm cleanup. For an S3-compatible store, set `endpoint` and `region` as appropriate; without `endpoint`, organismd uses AWS S3. organismd finds `workerd` on its `PATH` and refuses to start unless it is the release pinned in `src/workerd-version`.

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

`storageCredentials` gives each App's Instances credentials that reach only the App's Prefix; on MinIO or SeaweedFS set `backend` to `minio` or `seaweedfs`, and see [Scope storage credentials](#scope-storage-credentials) for the admin identity each backend needs. `prefix` mode keeps each App's key encrypted to the age identity in `secrets.identityFile` (from `age-keygen`; a regular file owned by organismd's user, mode 0600 or 0400). A fresh install must choose: with `storageCredentials` unset and no App in its Registry yet, organismd refuses to start, naming `prefix` with each backend, `bucketPerApp` with `r2`, and `shared`.

`api.listen` enables the TCP API that Alchemy uses; every TCP request needs an API token as its bearer token (below). The local `organismctl` client uses the API's Unix socket instead (by default under `$XDG_RUNTIME_DIR/organism/`, or under the user's state directory), which is an admin's. Keep tokens and bucket credentials in the environment, not the config file.

### API tokens

organismd keeps the TCP API's tokens itself, as SHA-256 hashes in `_organism/api-tokens.json`, and an operator mints them over the Unix socket ([ADR 0016](adr/0016-scoped-api-tokens.md)). Each has a role:

```sh
organismctl token create --name shop-ci --stack Shop --stage prod      # deploy: one stack's stages
organismctl token create --name shop-ci --stack Shop --stage prod --stage 'pr-*' --allow create,delete
organismctl token create --name console --observer                     # read-only, for the console
organismctl token create --name laptop --admin [--expires 2027-10-13]  # everything
organismctl token list
organismctl token revoke ID
```

`create` prints the token's value alone on stdout, once. Revoking a token, or its expiry, refuses its next request and any still unfinished, and ends the event and log streams and KV and R2 downloads it has open and the Stack leases it took, so another deploy can take the stage at once. A KV or R2 write already sent to the App still finishes. A **deploy** token's Scope is one Alchemy stack and its stages, each exact or a prefix ending in `*`: it reaches only Apps those stages manage (an App's `managedBy`, recorded by the deploy that created it), their State and Stack leases, and content-addressed Artifacts, and must present a Stack lease of its Scope on every request that changes an App. It creates, deletes or runs Operator commands (D1, KV and R2) only with `--allow create`, `delete` or `operator`, and `--app PATTERN` limits the names a create may take. Its `GET /status` lists only its Apps, and everything else, `/events` included, is 403. An **observer** reads status, events, and Apps' views and Workers. An **admin** token reaches everything. `ORGANISM_API_TOKEN` in organismd's environment, if set, is a break-glass admin token. An App no stack manages (created by an operator, or before leased creates) is an admin's alone; bind it to its stack with an admin's `alchemy deploy --adopt`. Until then a deploy that keeps its state in the Organism (`Organism.state()`) refuses to change or delete it, an admin's included; `organismctl` still can, and so can an admin's deploy that keeps its state elsewhere, which holds no Stack lease and whose Apps no stack ever manages. Give each repository's CI its own deploy token, and the console an observer token. Public hostnames are not limited per token yet (PRO-480).

Each App's Instance serves it on a loopback port from `portRange` (top level of the config), by default `{ "first": 20000, "last": 29999 }`, and keeps that port across restarts, since the App's Tailscale Service proxies to it. The range splits into blocks of four ports starting at `first`, one block per App: a public and a cluster (peer) port for each of the two Instances a Roll runs side by side, so a Roll alternates the App between its block's two Slots. Keep the range below the kernel's ephemeral range (`sysctl net.ipv4.ip_local_port_range`, by default 32768-60999 on Linux): otherwise an outgoing connection can take an Instance's port as its source port while the Instance is down, and the Service would then reach whatever holds it. Under the sandbox organismd refuses to start with a range that overlaps it. The sandbox also keeps Workers from connecting to any port in the range on any host, not just loopback, so narrow it to what your Apps need (four ports each) and keep it clear of ports your Workers fetch from. The range may not include `api.listen`, and must hold at least one block, and a block for every App; when it runs out, creating an App is refused, and an Instance that has to move reports the error in `organismctl status` until a block frees up. A Roll whose Instance finds the other Slot of its App's block taken fails and leaves the old Instance serving.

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

The daemon's configuration is global; Alchemy supplies each App's settings. An age identity (`secrets.identityFile`, or `"secrets": {}` with the systemd credential `organism-secrets-identity`) seals App secrets, Redacted State and scoped storage credentials. Remove the retired `secrets.listen` setting from older configs. organismd refuses to start with the identity in `ORGANISM_SECRETS_IDENTITY`. It also refuses the retired `celld` and `containers` sections: move `celld.portRange` to `portRange` and `celld.rollTimeoutSeconds` to `rollTimeoutSeconds`, and remove the rest. See [AGENTS.md](../AGENTS.md) for development-specific behavior and constraints.

organismd checks the identity file before reading it and refuses to start on an unsafe one: `secrets.identityFile` must be a regular file owned by organismd's uid with no group or other bits, and the credential a regular file owned by root or that uid with no other bits (systemd gives it mode 0440 or 0400). Before upgrading a daemon whose `identityFile` is more open, or owned by someone else, `chown` that file to organismd's user, `chmod 600` it and make sure the user can traverse its directory.

## Manage an existing App

Use the App's name from `organismctl status`:

```sh
organismctl app show APP_NAME          # settings, Instance, ownership, and cleanup state
organismctl app show APP_NAME --json   # full API response, including Instance environment values
organismctl app config APP_NAME        # committed configuration, Version, and Artifact as JSON
organismctl app update APP_NAME --memory-mb 512
```

Updates leave unspecified fields unchanged. Limits apply to the App's Instance; `--memory-mb auto` clears the explicit limit and restores automatic budget sharing. The App `env` is a whole-field replacement: repeat `--env KEY=VALUE` for every variable to keep. On workerd it is compatibility metadata stored with the App, not Worker bindings or process environment ([ADR 0027](adr/0027-commit-rolls-the-app-config.md#managed-app-settings)). `--clear-env` removes all of it. `show` and `update` print a summary by default (environment keys only), or the API response with `--json`. `config` prints pretty JSON by default, or compact JSON with `--json`. For an App of several Workers, `config` shows only the Worker deployed last; `app show --json` lists every Worker of its last Commit under `workers` (`role`, `script`, `artifact`), and `GET /apps/{name}/workers` adds each Worker's committed config.

A change to an App's memory or `env` **Rolls** it without stopping it, as does every Commit: workerd reads its config only at startup ([ADR 0023](adr/0023-stock-workerd-in-cluster-mode.md)), so an Instance of the next generation starts beside the old one in the other Slot, with its own data directory and port and the App's full memory share, so the host briefly runs over its memory budget. Once the new Instance is ready (it announces every listener and answers `/ready`), the change is recorded with the new Instance's generation and port in one Registry write, the Tailscale Service moves to the new port, and the old Instance gets SIGTERM, hands its Durable Objects over, and its data directory is deleted. Requests keep reaching the old Instance until then; one that arrives just as Serve switches over can get a 503, and an external ingress must follow the App's new `port`. An Instance killed without SIGTERM leaves its objects unavailable until its 20-second ownership lease expires. A new Instance that doesn't become ready within `rollTimeoutSeconds` (default 120) is stopped, the change is not applied, and the old Instance keeps serving its configuration, also across a crash or daemon restart. The update then fails, saying so, and status reports the failed Roll under the App's `roll` (`state: "failed"`) until a later change Rolls the App or returns it to the configuration its Instance runs. While a Roll runs, status lists both Instances and reports `roll` with `state: "rolling"` and `overcommitMb`, the memory the two Instances hold over the budget.

```sh
organismctl app update APP_NAME --env RUST_LOG=warn
organismctl app update APP_NAME --memory-mb auto --clear-env
organismctl app rotate-storage-credentials APP_NAME  # new storage key swapped in place, old one revoked
organismctl app delete APP_NAME        # type the exact App name to confirm
organismctl app delete APP_NAME --yes  # explicit confirmation for automation
```

**Each workerd Instance has a hard memory Ceiling.** From `budget.memoryMb`, subtract Apps with explicit `memoryMb` and divide the rest evenly among the other Apps. Each Instance receives its Ceiling at launch. Changing or clearing a committed App’s `memoryMb` Rolls it onto the new Ceiling; other Apps take their new shares the next time they start. During a Roll, the candidate gets its full Ceiling beside its predecessor. The kernel can OOM-kill an Instance that exceeds its cap; organismd logs `oom` and retries the acknowledged Commit after the normal crash backoff.

**An Instance may open as many files as organismd's hard limit allows.** workerd holds about five files for each Durable Object class while it starts, so an App with 256 classes needs about 1,300, more than the usual soft limit of 1,024. organismd raises each Instance's soft limit to the hard limit it was started with (on macOS to at most 10,240) and leaves its own limits alone. It never raises the hard limit: if that is under 2,048, a failed start names it, and you raise it yourself, with `LimitNOFILE` under systemd or `ulimit -Hn` in a shell.

**An Instance that stops answering is killed and restarted.** Open-source workerd enforces no CPU limit, so one request that never yields (an endless loop) holds the Instance's only thread and every other request waits behind it. organismd probes each Instance's `GET /ready` every second; once a serving Instance has failed every probe for `unreadyRestartSeconds` (top level of the config, default 30; workerd itself exits after about 60 s without progress, so a higher value gives a blocked Instance no more time), organismd SIGKILLs it with no drain, logs it, reports `unready` as its last exit, and restarts it after the normal crash backoff, counted in `restarts`. The requests it held fail. An Instance that is starting, being Rolled in or running D1 migrations is not affected. One that is merely busy for longer than the setting is killed too, so raise it for Apps that do long synchronous work or run long D1 queries ([ADR 0030](adr/0030-restart-unready-instances.md)).

**To restart one App by hand, change its memory limit**, which Rolls it onto a new Instance with the same Version, even while the old one hangs (it is killed after 10 s):

```sh
organismctl app show APP_NAME                     # note the current limit
organismctl app update APP_NAME --memory-mb 513   # any value other than the current one
organismctl app update APP_NAME --memory-mb 512   # optional: put it back, which Rolls it again
```

A change of `env` alone, or a deploy that changes nothing, does not start a new process. A deploy onto a hung App works; with D1 migrations it takes about 35 s longer, while the leases of the killed Instance lapse.

`limits.mode` defaults to `cgroup` and requires a delegated Linux cgroup v2 memory subtree. Use `limits.mode: "none"` for local development without enforcement (including on macOS); startup warns and `/status` reports the selected mode. `limits.maxRequestBodyBytes` caps request bodies at the router (default and maximum 1 GiB): a larger declared `Content-Length` gets 413 before the Worker starts, and a body without one is streamed and cut off at the limit, so the Worker's read of it fails. That failure does not survive a forward: if the Worker passes such a body on with `fetch(request)`, to a Durable Object or another Worker, the callee reads a body that was cut off (over the limit, or by a client that left) as a complete one. Where that matters, require a `Content-Length`, pass the stream over RPC, or read the body before forwarding it. A `GET` or `HEAD` body without a `Content-Length` is capped at 64 KiB. Remove the retired `budget.placementWeight` and App/Worker `placementWeight` settings before upgrading; the retired `celld` and `containers` config sections are refused (see [Run an Organism](#run-an-organism)).

**A backup of an App's data, D1 included, is a copy of the App's whole Prefix.** There is no backup or export command, so back up an App's KV, D1, Queue, R2 and Durable Object data by copying every object under its Prefix, and restore the Prefix whole. The Prefix doesn't hold the App's Registry record, sealed secrets or Artifacts, which live under `_organism/`. Never put a lifecycle or expiry rule on an App's Prefix, beyond aborting incomplete multipart uploads: workerd's cluster mode keeps its ownership and lease records there.

**Deleting an App permanently removes its entire Prefix and persistent data, not just its running Instances. There is no keep-data mode.** Without `--yes`, deletion requires terminal input and an exact-name confirmation. The command displays the managing Stack/stage when known and reports success only after the API confirms cleanup is complete. A failed or timed-out DELETE can still have started irreversible deletion: organismctl checks the App once, reports pending cleanup and retry timing when available, and exits unsuccessfully without sending another DELETE. Check `app show` or `status` for subsequent progress.

All App commands accept `--socket PATH` (or `ORGANISM_SOCKET`) and `--timeout-seconds N` before or after the App subcommand. Each API request has a 60-second deadline by default; confirmation time is excluded, and a deletion failure's follow-up state check is capped at five seconds. Increase the deadline for a slow Roll or large Prefix cleanup: a Roll can take up to `rollTimeoutSeconds` (120 s by default), and organismd finishes it even if `app update` gives up waiting, so check `organismctl app show` for its `roll`.

Operator updates and deletion do not edit Alchemy state. For an App managed by Alchemy, change or destroy its Stack for lasting desired-state changes.

## Work with an App's data

Use `organismctl d1`, `organismctl kv`, and `organismctl r2` on the daemon host. They connect to organismd's management socket (`--socket` or `ORGANISM_SOCKET`), not to the App's public URL. Use the deployed database identity, KV namespace ID (the binding name if the Artifact has no `id`), or R2 bucket name. The same names in another App refer to different storage.

```sh
organismctl d1 shop execute orders --command 'select count(*) from orders'
organismctl kv shop put cache images/logo --file logo.png
organismctl kv shop get cache images/logo > logo.png
organismctl kv shop list cache --prefix images/
printf '%s' '{"keys":["old-a","old-b"]}' | organismctl kv shop bulk delete cache
organismctl r2 shop put photos images/original --file original.jpg --content-type image/jpeg
organismctl r2 shop head photos images/original
organismctl r2 shop get photos images/original > original.jpg
printf '%s' '{"keys":["old-a","old-b"]}' | organismctl r2 shop multi-delete photos
```

`put` reads an inline value, `--file PATH`, or stdin when neither is given. `get` writes raw bytes to stdout. Bulk commands read JSON from `--file PATH` or stdin. `--timeout-seconds` defaults to 60 for CLI requests.

The management HTTP API exposes these methods below `/apps/{name}`. Percent-encode each resource and key as one path segment, including any `/` inside a key.

| Method | Path | Request / response |
| --- | --- | --- |
| GET, PUT, DELETE | `/kv/{namespace}/keys/{key}` | Raw value bytes for GET/PUT; PUT and DELETE return 204. Optional PUT `CF-KV-Metadata` JSON header and `expiration` or `expiration_ttl` query. |
| GET | `/kv/{namespace}/list` | JSON page; optional `prefix`, `cursor`, `limit`. |
| POST | `/kv/{namespace}/bulk/get` | `{ "keys": ["a"], "type": "text", "withMetadata": false }`; value map, with `null` for missing keys. `type` and `withMetadata` are optional. |
| POST | `/kv/{namespace}/bulk/put` | `{ "entries": [{ "key": "a", "value": "hello" }] }`; optional per-entry `base64`, `metadata`, `expiration`, `expirationTtl`. |
| POST | `/kv/{namespace}/bulk/delete` | `{ "keys": ["a"] }`. |
| GET, HEAD, PUT, DELETE | `/r2/{bucket}/objects/{key}` | GET streams bytes and accepts `Range`; HEAD returns object headers; PUT streams raw bytes and returns JSON metadata; DELETE returns 204. |
| GET | `/r2/{bucket}/list` | JSON page; optional `prefix`, `cursor`, `limit`, `delimiter`, `startAfter`. |
| POST | `/r2/{bucket}/multi-delete` | `{ "keys": ["a"] }` (1–1000 keys); returns 204. |

KV bulk puts and deletes accept 1–1000 entries and try each key independently and return `{"results":[{"key":"a","status":204}]}` in input order, with an `error` on each failed entry. They are not transactions; the CLI prints these results and exits nonzero if any entry fails.

On TCP, a deploy token must have `operator` and reach the App's Scope; observers cannot use these routes. An unbound resource returns 404, a Roll returns 409, and no acknowledged Instance returns 503. `operator.maxBodyBytes` limits management request bodies to 100 MiB by default; the underlying protocols may have smaller limits (for example, 25 MiB per KV value). A D1 reply (query results or the migration list) over 32 MiB of JSON is refused with 400; its statements may already have run. organismd stages an upload whole in an unnamed file in its `TMPDIR` (`/tmp` by default) before it forwards it, so one that is cut short, by its client or by the end of its API token, never reaches the Instance. Leave room there for `operator.maxBodyBytes` for each App uploading at once: an App takes one Operator request at a time. The retired `organismctl celld` and `POST /apps/{name}/celld` are no longer available.

## Sandbox Instances

Every Instance runs in its own [Landlock](https://docs.kernel.org/userspace-api/landlock.html) domain unless the config sets `sandbox.mode` to `none` ([ADR 0011](adr/0011-landlock-node-sandbox-and-public-endpoint.md)). An Instance can read and write only its own data directory, read its own bucket credentials file, read and run workerd and the system libraries, read the host files name resolution and TLS need, connect to any TCP port except those in `portRange` and the TCP API's, bind only its own Slot's two ports, and connect within the range only to the other Slot's cluster port, where a Roll's two Instances peer; it can't reach either public port, so a Worker can't reach its own Instance's ports. It can't signal processes or reach abstract UNIX sockets outside its domain. It runs with `NoNewPrivs`, and with `HOME`, `TMPDIR` and its working directory inside its data directory. Each Instance's Operator socket (the D1, KV and R2 operator routes) is a private Unix socket organismd binds and hands to workerd.

```jsonc
"sandbox": {
  "mode": "landlock",            // default; "none" runs Instances unconfined, with organismd's uid
  "readPaths": ["/opt/certs"],   // more paths every Instance may read
  "apiApps": ["console"],        // Apps whose Instances may connect to the TCP API
}
```

Under `landlock`, organismd refuses to start without Landlock ABI 9, with a `portRange` overlapping the ephemeral range, or with a `readPaths` entry that holds `dataDir` or one of organismd's own credentials (the secrets identity, the tunnel token, the API socket). For the Console to read `/events` through the native private binding, include its App in `apiApps` and set `api.listen` to a concrete address. The binding targets only the bound authenticated listener, including when `sandbox.mode` is `none`; an absent or wildcard listener does not provide it. `organismctl status` prints a `Sandbox:` line (with a warning under `none`), and `GET /status` reports `sandbox: {mode, abi}` and each Instance's `sandboxed`.

The App Worker's outbound network is public, private and local addresses with TLS, not workerd's public-only default (INFRA-456 decision): every App Worker's `globalOutbound` is the generated `__organism-network` service. Workers therefore reach loopback, LAN and tailnet hosts, but never link-local or cloud metadata addresses (`169.254.0.0/16`, `fe80::/10`, `fd00:ec2::254`, `fd20:ce::254`, `fd00:c1::a9fe:a9fe`, `fd00:42::42`, `100.100.100.200`, `168.63.129.16`), so a cloud host's instance metadata service stays unreachable whatever `sandbox.mode` is. Landlock, not this filter, keeps a Worker off other Apps' ports, its own Instance's ports, the API and Pingap; under `sandbox.mode` `none` an unconfined Worker reaches them all. The R2 proxy keeps its own store-only outbound.

When a Worker or workerd fails on a denied path or port, read the denial from the kernel log: `journalctl -k` (or the audit log) records each one, since Instances enforce their ruleset with Landlock's audit logging on. Add a path workerd needs on your host to `readPaths`. An Instance also gets no internet sockets but TCP and UDP and no `io_uring`, since the port rules cover plain TCP only, and can't send with TCP Fast Open (`MSG_FASTOPEN`), which Landlock checks only from Linux 7.2; those refusals aren't logged. The sandbox doesn't filter UDP or connections to LAN or tailnet hosts, and every Instance still holds the shared bucket credentials (see the ADR's residual risks) unless [storage credentials are scoped](#scope-storage-credentials).

## Sealed State and rotating secrets

A Commit carries each Worker's **App secrets** by script and binding name (`POST /apps/{name}/commit`): text, JSON and `cryptoKey` values (the last from raw or JWK key material). They become native `text`, `json` and `cryptoKey` bindings in the App Config, which a Worker reads from its `env`, including in a Durable Object constructor. organismd stores an immutable age-encrypted set and records only its opaque reference in the App Registry; the generated Config reaches the Instance through stdin. The values never become part of an Artifact or the Version. There is no broker, App token, `PUT /apps/{name}/secrets` or wrapper env view; redeploy older Apps with their secrets from the deployment inputs.

organismd seals every Redacted value in the Alchemy State it keeps (including a Worker's native binding values) with the secrets identity, so the bucket and its backups never hold them in plaintext ([ADR 0017](adr/0017-seal-redacted-values-in-alchemy-state.md)). The identity therefore protects State too: keep its backup, since without it reads and deploys of stacks with secrets fail. An Organism without a `secrets` section refuses State holding a Redacted value.

After upgrading from a release that stored them in plaintext:

1. Deploy organismd. In the background it reseals the existing State in place; `organismctl status` shows `State reseal: running`, then `done`.
2. Run `organismctl status --json` and read `stateReseal.rotate`: each stack and stage, its Apps, and the names of the secrets that sat in plaintext.
3. Rotate each listed secret at its source (Doppler, `.env`, …) and run `alchemy deploy`; the entry clears once the stage no longer holds the old value. Rotate the daemon's `ORGANISM_API_TOKEN` too if a console was ever deployed with it. The first deploy of each Worker with secrets after upgrading updates it once, since its secrets digest is now keyed.
4. Once a backup taken after the reseal is verified, forget the backup snapshots taken before it, and compact the storage (for SeaweedFS, `volume.vacuum`) so overwritten objects are gone.

## Scope storage credentials

In `shared` mode every App's Instances hold organismd's own bucket credentials, which reach every other App's Prefix and organismd's state under `_organism/`. A fresh install has to choose a mode: while `storageCredentials` is unset and the Registry holds no live App, organismd refuses to start (`storageCredentials: unset on an Organism with no Apps yet; …`), naming the choices. An existing Organism, one with Apps, that leaves it unset keeps running in `shared` mode, as before, and organismd logs a warning at startup; set `"mode": "shared"` to keep that deliberately and silence the warning. On MinIO, AWS S3 and SeaweedFS, `prefix` mode gives each App credentials of its own that reach only its Prefix:

```jsonc
"storageCredentials": {
  "mode": "prefix", // or "shared", or "bucketPerApp" (below)
  "backend": "minio", // or "aws" or "seaweedfs"; "r2" with "bucketPerApp"
  // Optional: the admin identity that issues them. Unset, organismd uses its
  // own AWS_* credentials. The secret lives only in a 0600 file.
  "adminAccessKeyId": "organism-admin",
  "adminSecretKeyFile": "/run/secrets/organism-minio-admin"
}
```

Before an App's first Instance starts, organismd creates a MinIO user and canned policy for it through MinIO's admin API (both named `organism-<16 hex>` from the Organism's id and the App's name), granting `s3:GetObject`, `s3:PutObject`, `s3:DeleteObject` and `s3:AbortMultipartUpload` on `<bucket>/<app>/*` and `s3:ListBucket` on the bucket only for the `<app>/*` prefix. It then proves the key: it must write, read, list and delete inside the Prefix, and be refused writing `_organism/`, a sibling Prefix and the bucket root, reading and deleting under `_organism/` and a sibling Prefix, and listing the whole bucket, a sibling Prefix and `_organism/`. An App whose key fails is not created (or, when an existing Organism switches to `prefix`, stays on organismd's own credentials, below), and the key is removed again. organismd stores the key encrypted to the secrets identity in the App's secrets namespace (`_organism/secrets/<app>/<created>/storage-credentials.age`), so a restart or a new lease holder reuses it; `prefix` mode therefore needs the `secrets` section. Deleting an App removes its user and policy after its Prefix; should MinIO refuse, the delete fails and is retried with the App's cleanup backoff, and the stored key goes only once the key is revoked. See [ADR 0015](adr/0015-per-app-storage-credentials.md). The admin identity needs MinIO's `admin:CreateUser`, `admin:DeleteUser`, `admin:CreatePolicy`, `admin:DeletePolicy` and `admin:AttachUserOrGroupPolicy`.

As it starts in `prefix` or `bucketPerApp` mode, after it takes the Bucket lease and before it restores any App, organismd checks the admin identity: it issues, probes and revokes throwaway credentials under the name `organism.startup-check`, which no App can have (an App name holds only lowercase letters, digits and dashes), and on R2 removes their bucket too. If any step fails it refuses to start, naming the store and the step, such as `storageCredentials: the startup check failed to issue throwaway storage credentials on MinIO at http://…`.

To replace an App's key, say after a suspected leak, run `organismctl app rotate-storage-credentials APP_NAME` (`POST /apps/{name}/storage-credentials/rotate`): organismd issues and proves a second key beside the App's, stores it, replaces the running Instance's credentials file by rename (workerd rereads it, so there is no Roll or restart and the PID and generation stay), and revokes the old key once the Instance is confirmed on the new one. If organismd stops mid-rotation, its next start finishes it. The second key is, on MinIO, a second user, `organism-<16 hex>-1`, under the same policy (each rotation alternates between the two); on AWS and SeaweedFS, a second access key of the App's user (on AWS, any third key a rotation cut short left is deleted first, since a user holds at most two); and on R2, a second token of the App's name. A swap that fails leaves the App, and the stored key, on the old one, and revokes the new. An App left on organismd's own credentials by a failed switch from `shared` (below) is issued a key of its own instead, and organismd's own simply stop being used. A rotation in `shared` mode is refused (409).

`GET /status` reports the mode and backend as `storageCredentials` (`{"mode": "prefix", "backend": "minio"}`), and `organismctl status` prints them (`Storage credentials: prefix (minio)`). Each App's view (`GET /apps/{name}`, `/status`, `/events`) reports `storageCredentials`: `state` is `shared` in `shared` mode, else `pending` before the App's key is issued, `issued` once it holds it, `revoking` while its delete revokes it, and `error` when issuing failed, with the last error as `error`; `organismctl app show` prints `STORAGE CREDENTIALS` and `STORAGE CREDENTIALS ERROR`, and `organismctl status` prints the error. Neither ever reports a key, a secret or an access key id.

### Switch an existing Organism from `shared` to `prefix`

No data is copied: each App keeps its Prefix and its Durable Objects, and only the key its Instances hold changes.

1. Add the `secrets` section if the Organism has none, then the `storageCredentials` section above.
2. Restart organismd. As it restores the Apps, one at a time, it issues and proves each App's key and starts the App's Instance on it, so no App is down longer than any restart takes.
3. Read the log or `organismctl status`. An App whose key fails the probe logs `App <name> stays on organismd's own storage credentials: <why>`, keeps serving on organismd's own credentials, and its key is removed again; status reports its storage credentials as `error` with that reason. The other Apps still move. Fix the cause, then rotate the App's credentials or restart organismd to move it.
4. Confirm each App holds its own key: `mc admin user list <alias>` lists one `organism-<16 hex>` user per App.

Switching back to `shared` hands every App organismd's own credentials again but removes no MinIO user; remove them with `mc admin user remove` and `mc admin policy remove`. Switching an Organism that has Apps to `bucketPerApp` is refused at startup (`storageCredentials.mode: bucketPerApp keeps each App in a bucket of its own, but Apps <names> keep their data in Prefixes of this Organism's bucket, and organismd can't copy a Prefix into a bucket yet`), since nothing copies a Prefix into a bucket of its own yet.

On AWS S3, set `"backend": "aws"` (no `endpoint` needed). For each App organismd creates an IAM user under the path `/organism/` (named `organism-<16 hex>` as on MinIO), gives it the same policy as an inline policy named `organism-prefix`, deletes any access key the user already has and creates a new one, all through IAM's global endpoint (`iam.amazonaws.com`). IAM takes a few seconds to honour a new key, so organismd repeats a failing probe for up to about 30 seconds before it gives up. Deleting an App deletes the user's access keys, its policy and the user. The admin identity needs this IAM policy, with your account id:

```json
{
  "Version": "2012-10-17",
  "Statement": [
    {
      "Effect": "Allow",
      "Action": [
        "iam:CreateUser",
        "iam:DeleteUser",
        "iam:PutUserPolicy",
        "iam:DeleteUserPolicy",
        "iam:CreateAccessKey",
        "iam:DeleteAccessKey",
        "iam:ListAccessKeys"
      ],
      "Resource": "arn:aws:iam::<account>:user/organism/organism-*"
    }
  ]
}
```

`iam:PutUserPolicy` lets whoever holds the admin identity give those users any policy, so keep it confined to the `/organism/` path and out of every Instance's reach (organismd never hands it to a workerd process).

On SeaweedFS, set `"backend": "seaweedfs"` and point `endpoint` at the S3 gateway. organismd issues each App's key through the embedded IAM API on the S3 port: it deletes any earlier user of that name, then creates the user (`organism-<16 hex>`, as on MinIO), puts the same policy on it as the inline policy `organism-prefix`, and creates its access key; deleting the App deletes the policy and the user with its keys. SeaweedFS must be 4.32 or newer (older releases either refuse listing inside the Prefix or let the key list the whole bucket, so the probe fails every create), and the gateway must run with `-s3.iam.readOnly=false` (`weed s3` or `weed server -s3`; the default `true` refuses every IAM write). The admin identity needs the `Admin` action in the gateway's `-s3.config`. To move an existing Organism over, check the version with `weed version`, upgrade if needed, add the flag, restart SeaweedFS, set `storageCredentials`, and restart organismd.

Cloudflare R2 can't confine a key to a prefix, so on R2 use `bucketPerApp`, which gives each App a bucket of its own and an API token that reaches only that bucket's objects:

```jsonc
"storageCredentials": {
  "mode": "bucketPerApp",
  "backend": "r2",
  "accountId": "<your Cloudflare account id>",
  // A 0600 file holding a Cloudflare API token with "Workers R2 Storage
  // Write" and "Account API Tokens Write" on the account.
  "apiTokenFile": "/run/secrets/organism-cloudflare-api-token"
}
```

organismd's own `AWS_*` credentials (an R2 token's S3 credentials, with `endpoint` `https://<account id>.r2.cloudflarestorage.com` and `region` `auto`) must reach every bucket of the account, since organismd reads and deletes each App's bucket. Each App's bucket and token are named `organism-<16 hex>`; the App's Prefix lives in it under the App's name, and `_organism/` stays in organismd's bucket. The key is proved as in `prefix` mode: inside its bucket it must reach the Prefix, and in organismd's bucket it must be refused. Deleting an App empties and deletes its bucket, then deletes its token. Use `bucketPerApp` only for a new Organism: switching one that has Apps would strand their data in organismd's bucket.

## Migrate from celld

Celld-era Apps are not converted in place: workerd refuses a disk already holding Durable Objects, and its storage format and object IDs differ ([ADR 0023](adr/0023-stock-workerd-in-cluster-mode.md)). [`tools/organism-migrate`](../tools/organism-migrate/README.md) is a separate workspace, not part of `organismctl`, and not a complete cutover tool: with the Organism, its celld fleet and workerd all stopped, it exports an App's legacy data (`export`), converts it into the workerd layout under the Bucket lease (`import`, which also publishes a versionless workerd Registry stub that reserves the App but starts no Instance), and checks the result read-only (`verify`). The Stack redeploy that Commits the App is a separate step.

Migration keeps the old data. Legacy celld objects, the Artifacts and an authenticated raw recovery copy of the original Registry record (`_organism/celld-backup/apps/<app>.json`) stay in the bucket. `organism-migrate prune` is a read-only preview of the exact celld LTX segment keys that could go; it has no apply mode. `organism-migrate rollback` restores the legacy Registry record offline, only for an App that was never deployed and only before its first workerd launch attempt; it is not a reverse sync, and it neither deletes keys nor copies newer workerd state back. See the tool's README for each command's arguments and preconditions.
