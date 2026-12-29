# organismctl

Run several applications side by side on one host, each as its own [workerd](https://github.com/cloudflare/workerd) cluster. organismctl supervises their processes, divides the host's resources between them, confines each one to a Landlock sandbox, and puts each one behind its own Tailscale Service or a loopback port of its own, and, if it opts in, a public hostname through Cloudflare Tunnel. Deploy Workers through [Alchemy](https://alchemy.run/) without managing a separate workerd Cluster, bucket layout, or listener for each application.

This repository contains **organismd** (the daemon), **organismctl** (its command-line client), and a local Alchemy provider package in [`packages/alchemy`](packages/alchemy). The provider package is prepared for distribution as Bun-only TypeScript source through the private Forgejo npm registry.

## How it works

An App owns one **Cluster** (stock workerd in cluster mode, [ADR 0023](docs/adr/0023-stock-workerd-in-cluster-mode.md)), one **Prefix** in a shared bucket, and exactly one **Instance** (a workerd process), so a Cluster has one Instance at the App's Prefix. An Instance is `<app>.<generation>` with its own data directory under `<dataDir>/apps/<app>/nodes/<generation>` and a loopback public port, both of which `organismctl status` reports (`<app>/<generation>` and `PUBLIC`; `generation` and `publicPort` with `--json`). The App's Registry record keeps the generation and port. A crash restart and a daemon restart keep the Instance's generation, data directory and port; a Commit or a settings change Rolls the App onto the other Slot, a new generation on a new port. If something else took the port while an Instance was down, it starts on a new one, which status shows and the Registry record then keeps. Each App's view also reports its Instance's current port as `port`, which an App's Tailscale Service proxies to and an external ingress can follow. organismd never sits in an App's request path. An App's KV, D1, Queue, R2, and Durable Object data stay under its Prefix; binding the same named resource from two Apps does not share their data. Unless the config scopes them (see [Scope storage credentials](#scope-storage-credentials)), all Apps use the same bucket credentials, so this is not a per-App IAM boundary. Every Instance runs in its own Landlock domain, which keeps it out of organismd's credentials, other Apps' data directories and Instances, and the TCP API (see [Sandbox Instances](#sandbox-instances)).

Alchemy builds a Worker into an **Artifact** and stages it with organismd. Its App **Commits** all its Workers as one generated **App Config**, whose content hash is the **Version** (secret values are excluded, and asset bodies are not in it). The first Commit starts the App, and later Commits Roll it onto the other Slot ([ADR 0027](docs/adr/0027-commit-rolls-the-app-config.md)). organismd keeps the App **Registry**, staged Artifacts, Alchemy state, and sealed App secrets in the same bucket under `_organism/`. A **Bucket lease** prevents two daemons from owning that bucket at once; a **Stack lease** prevents concurrent Alchemy deployments of one stack and stage from interleaving their state changes. A replacement host can restore the Organism from the bucket. The daemon's own config and an App's settings (`memoryMb`, `env`, owner) are separate: the config is global, and Alchemy supplies each App's settings.

The provider supports Workers, Durable Objects, KV, D1, R2, Queues, Cron Triggers, and static assets; containers are not supported. The Worker is the deploy unit: Workers joined by service bindings (`bindWorker`, `Fetch`, or a Worker in `env`) are one App, sharing its Instance and data, and the App is named after its anchor Worker. Every App gets a generated `__organism-router` service in its App Config (see [Join a tailnet](#join-a-tailnet)), and each Worker has a Tailscale Service name of its own, its script name, unless its `workersDev` is off. For the domain terms and design trade-offs, see [CONTEXT.md](CONTEXT.md) and the [architecture decisions](docs/adr/).

## Nix packages

Build organismctl and its matched stock workerd on x86_64-linux through the [distribution flake or ordinary package imports](docs/nix.md). The distribution build is independent of the development shell; source-release access and daemon runtime prerequisites still apply.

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

`storageCredentials` gives each App's Instances credentials that reach only the App's Prefix; on MinIO or SeaweedFS set `backend` to `minio` or `seaweedfs`, and see [Scope storage credentials](#scope-storage-credentials) for the admin identity each backend needs. `prefix` mode keeps each App's key encrypted to the age identity in `secrets.identityFile` (a 0600 file, from `age-keygen`). A fresh install must choose: with `storageCredentials` unset and no App in its Registry yet, organismd refuses to start, naming `prefix` with each backend, `bucketPerApp` with `r2`, and `shared`.

`api.listen` enables the TCP API that Alchemy uses; every TCP request needs an API token as its bearer token (below). The local `organismctl` client uses the API's Unix socket instead (by default under `$XDG_RUNTIME_DIR/organism/`, or under the user's state directory), which is an admin's. Keep tokens and bucket credentials in the environment, not the config file.

### API tokens

organismd keeps the TCP API's tokens itself, as SHA-256 hashes in `_organism/api-tokens.json`, and an operator mints them over the Unix socket ([ADR 0016](docs/adr/0016-scoped-api-tokens.md)). Each has a role:

```sh
organismctl token create --name shop-ci --stack Shop --stage prod      # deploy: one stack's stages
organismctl token create --name shop-ci --stack Shop --stage prod --stage 'pr-*' --allow create,delete
organismctl token create --name console --observer                     # read-only, for the console
organismctl token create --name laptop --admin [--expires 2027-10-13]  # everything
organismctl token list
organismctl token revoke ID
```

`create` prints the token's value alone on stdout, once. A **deploy** token's Scope is one Alchemy stack and its stages, each exact or a prefix ending in `*`: it reaches only Apps those stages manage (an App's `managedBy`, recorded by the deploy that created it), their State and Stack leases, and content-addressed Artifacts, and must present a Stack lease of its Scope on every request that changes an App. It creates, deletes or runs Operator commands (D1, KV and R2) only with `--allow create`, `delete` or `operator`, and `--app PATTERN` limits the names a create may take. Its `GET /status` lists only its Apps, and everything else, `/events` included, is 403. An **observer** reads status, events, and Apps' views and Workers. An **admin** token reaches everything. `ORGANISM_API_TOKEN` in organismd's environment, if set, is a break-glass admin token. An App no stack manages (created by an operator, or before leased creates) is an admin's alone; bind it to its stack with an admin's `alchemy deploy --adopt`. Give each repository's CI its own deploy token, and the console an observer token. Public hostnames are not limited per token yet (PRO-480).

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

The daemon's configuration is global; Alchemy supplies each App's settings. An age identity (`secrets.identityFile`, or `"secrets": {}` with the systemd credential `organism-secrets-identity`) seals App secrets, Redacted State and scoped storage credentials. Remove the retired `secrets.listen` setting from older configs. organismd refuses to start with the identity in `ORGANISM_SECRETS_IDENTITY`. It also refuses the retired `celld` and `containers` sections: move `celld.portRange` to `portRange` and `celld.rollTimeoutSeconds` to `rollTimeoutSeconds`, and remove the rest. See [AGENTS.md](AGENTS.md) for development-specific behavior and constraints.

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

On TCP, a deploy token must have `operator` and reach the App's Scope; observers cannot use these routes. An unbound resource returns 404, a Roll returns 409, and no acknowledged Instance returns 503. `operator.maxBodyBytes` limits management request bodies to 100 MiB by default; the underlying protocols may have smaller limits (for example, 25 MiB per KV value). Known-length uploads stream directly, while the daemon stages an unknown-length upload in a temporary file to enforce the ceiling before forwarding it. The retired `organismctl celld` and `POST /apps/{name}/celld` are no longer available.

## Sandbox Instances

Every Instance runs in its own [Landlock](https://docs.kernel.org/userspace-api/landlock.html) domain unless the config sets `sandbox.mode` to `none` ([ADR 0011](docs/adr/0011-landlock-node-sandbox-and-public-endpoint.md)). An Instance can read and write only its own data directory, read and run workerd and the system libraries, read the host files name resolution and TLS need, connect to any TCP port except those in `portRange` and the TCP API's, bind only its own Slot's two ports, and connect within the range only to the other Slot's cluster port, where a Roll's two Instances peer; it can't reach either public port, so a Worker can't reach its own Instance's ports. It can't signal processes or reach abstract UNIX sockets outside its domain. It runs with `NoNewPrivs`, and with `HOME`, `TMPDIR` and its working directory inside its data directory. Each Instance's Operator socket (the D1, KV and R2 operator routes) is a private Unix socket organismd binds and hands to workerd.

```jsonc
"sandbox": {
  "mode": "landlock",            // default; "none" runs Instances unconfined, with organismd's uid
  "readPaths": ["/opt/certs"],   // more paths every Instance may read
  "apiApps": ["console"],        // Apps whose Instances may connect to the TCP API
}
```

Under `landlock`, organismd refuses to start without Landlock ABI 9, with a `portRange` overlapping the ephemeral range, or with a `readPaths` entry that holds `dataDir` or one of organismd's own credentials (the secrets identity, the tunnel token, the API socket). For the Console to read `/events` through the native private binding, include its App in `apiApps` and set `api.listen` to a concrete address. The binding targets only the bound authenticated listener, including when `sandbox.mode` is `none`; an absent or wildcard listener does not provide it. `organismctl status` prints a `Sandbox:` line (with a warning under `none`), and `GET /status` reports `sandbox: {mode, abi}` and each Instance's `sandboxed`.

The App Worker's outbound network is public, private and local addresses with TLS, not workerd's public-only default (INFRA-456 decision): every App Worker's `globalOutbound` is the generated `__organism-network` service. Workers therefore reach loopback, LAN and tailnet hosts, but never link-local addresses (`169.254.0.0/16`, `fe80::/10`), so a cloud host's instance metadata service stays unreachable whatever `sandbox.mode` is. Landlock, not this filter, keeps a Worker off other Apps' ports, its own Instance's ports and the API; under `sandbox.mode` `none` an unconfined Worker reaches them all. The R2 proxy keeps its own store-only outbound.

When a Worker or workerd fails on a denied path or port, read the denial from the kernel log: `journalctl -k` (or the audit log) records each one, since Instances enforce their ruleset with Landlock's audit logging on. Add a path workerd needs on your host to `readPaths`. The sandbox doesn't filter UDP or connections to LAN or tailnet hosts, and every Instance still holds the shared bucket credentials (see the ADR's residual risks) unless [storage credentials are scoped](#scope-storage-credentials).

## Sealed State and rotating secrets

A Commit carries each Worker's **App secrets** by script and binding name (`POST /apps/{name}/commit`): text, JSON and `cryptoKey` values (the last from raw or JWK key material). They become native `text`, `json` and `cryptoKey` bindings in the App Config, which a Worker reads from its `env`, including in a Durable Object constructor. organismd stores an immutable age-encrypted set and records only its opaque reference in the App Registry; the generated Config reaches the Instance through stdin. The values never become part of an Artifact or the Version. There is no broker, App token, `PUT /apps/{name}/secrets` or wrapper env view; redeploy older Apps with their secrets from the deployment inputs.

organismd seals every Redacted value in the Alchemy State it keeps (including a Worker's native binding values) with the secrets identity, so the bucket and its backups never hold them in plaintext ([ADR 0017](docs/adr/0017-seal-redacted-values-in-alchemy-state.md)). The identity therefore protects State too: keep its backup, since without it reads and deploys of stacks with secrets fail. An Organism without a `secrets` section refuses State holding a Redacted value.

After upgrading from a release that stored them in plaintext:

1. Deploy organismd. In the background it reseals the existing State in place; `organismctl status` shows `State reseal: running`, then `done`.
2. Run `organismctl status --json` and read `stateReseal.rotate`: each stack and stage, its Apps, and the names of the secrets that sat in plaintext.
3. Rotate each listed secret at its source (Doppler, `.env`, …) and run `alchemy deploy`; the entry clears once the stage no longer holds the old value. Rotate the daemon's `ORGANISM_API_TOKEN` too when a console carries it. The first deploy of each Worker with secrets after upgrading updates it once, since its secrets digest is now keyed.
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

Before an App's first Instance starts, organismd creates a MinIO user and canned policy for it through MinIO's admin API (both named `organism-<16 hex>` from the Organism's id and the App's name), granting `s3:GetObject`, `s3:PutObject`, `s3:DeleteObject` and `s3:AbortMultipartUpload` on `<bucket>/<app>/*` and `s3:ListBucket` on the bucket only for the `<app>/*` prefix. It then proves the key: it must write, read, list and delete inside the Prefix, and be refused writing `_organism/`, a sibling Prefix and the bucket root, reading and deleting under `_organism/` and a sibling Prefix, and listing the whole bucket, a sibling Prefix and `_organism/`. An App whose key fails is not created (or, when an existing Organism switches to `prefix`, stays on organismd's own credentials, below), and the key is removed again. organismd stores the key encrypted to the secrets identity in the App's secrets namespace (`_organism/secrets/<app>/<created>/storage-credentials.age`), so a restart or a new lease holder reuses it; `prefix` mode therefore needs the `secrets` section. Deleting an App removes its user and policy after its Prefix; should MinIO refuse, the delete fails and is retried with the App's cleanup backoff, and the stored key goes only once the key is revoked. See [ADR 0015](docs/adr/0015-per-app-storage-credentials.md). The admin identity needs MinIO's `admin:CreateUser`, `admin:DeleteUser`, `admin:CreatePolicy`, `admin:DeletePolicy` and `admin:AttachUserOrGroupPolicy`.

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

## Join a tailnet

An Organism can join a [Tailscale](https://tailscale.com) tailnet as a tagged node. organismd runs its own `tailscaled` (1.98.9 or newer, the first release with the Serve and Services fixes for TS-2026-005, TS-2026-007 and TS-2026-008; pinned in the devenv) in userspace networking, so it needs no `tailscaled` installed or configured on the host and leaves any host node alone. Add a `tailscale` section to the config:

```jsonc
"tailscale": {
  "hostname": "organism",       // the node's hostname; default "organism"
  "tags": ["tag:organism"],     // the node's tags; default ["tag:organism"]
  "serviceTags": ["tag:organism-svc"], // each App's service tags; default ["tag:organism-svc"]
  "apiService": "organism-api", // optional: serve the API as svc:organism-api; needs api.listen
  "apiServiceTags": ["tag:organism-api"], // the API Service's tags; required with apiService
  "port": 41642,                // optional: tailscaled's UDP port; default 0, a random one
}
```

Put an OAuth client secret with the `auth_keys` and `services` scopes, whose client holds the node's tags, in `ORGANISM_TAILSCALE_CLIENT_SECRET` (never the config file). organismd refuses to start without it. When the node has no state, organismd exchanges the secret for a token, mints a single-use, pre-authorized auth key carrying the tags, and joins with it; `tailscaled` never sees the secret. The node's state lives in `<dataDir>/tailscale`, so a restart rejoins as the same device without minting a key. `tailscaled` runs with `--no-logs-no-support` and listens for peers on UDP `port`. With the default random port a host firewall that drops unsolicited UDP leaves every client on a DERP relay; set a fixed port and open it in the firewall so they connect directly. Its its LocalAPI socket is `$XDG_RUNTIME_DIR/organism-<hash>.sock` (else `/tmp/organism-<hash>.sock`); if that path is too long for a Unix socket, organismd refuses to start and names it. `tailscaled` runs only while organismd holds the Bucket lease, and is restarted with backoff if it exits. `organismctl status` shows the node's state, name, tags and MagicDNS suffix. The hostname and tags apply when the node joins; change them for an existing node by removing its state.

Each Worker gets a [Tailscale Service](https://tailscale.com/docs/features/tailscale-services) of its own, named after its script, `svc:<script>`, and reachable at `https://<script>.<tailnet>.ts.net` once the tailnet approves the node as its host, unless the stack sets the Worker's `workersDev: false` (as on Cloudflare, where `workersDev` gives a Worker its own `workers.dev` URL). An App's anchor Worker's script is the App's name, so a single-Worker App's service is `svc:<app name>`. organismd defines each service through the Tailscale API (HTTPS on 443, the Worker's own tags or else the `serviceTags`, and a comment naming the Organism and App, and the Worker Service for one not named like the App, which marks it as organismd's), serves it from `tailscaled` by proxying HTTPS 443 straight to the App's Instance on `127.0.0.1:<port>`, and only then advertises it. When the Instance's port changes, organismd moves the Serve target in place without redefining or unadvertising the service. The service stays advertised while its Instance is unhealthy, so clients then get Serve's 502; the service's state reports approval, and the Instance's `healthy` its health. organismd does this at every start, after every create or delete, and every 30 seconds, so every service comes back after a restart or on another host that takes the bucket over, and nothing else stays in the node's serve config or advertised services. A service of that name that organismd didn't define is left alone. Each App's view (`GET /apps/{name}`, `GET /status`, `organismctl app show` and `organismctl status`) reports each Worker's service name, URL and state: `defining`, `awaitingApproval` (defined, served and advertised, but the node is not yet approved to host it; organismd advertises it again on each pass until it is, since the node never re-checks a definition on its own), `serving`, `conflict` (someone else's service holds the name), or `error`, with the latest error. A service's state never fails an App's create, update or Commit. Deleting an App stops its Instance while its service stays advertised and served, so the Instance finishes the requests it already accepted and their clients receive the responses (workerd keeps serving its connections for up to 1.8 s after SIGTERM, and there is no 503 draining answer); only then does it stop advertising and serving the service and delete the definition as part of the App's cleanup, so the DELETE succeeds only once the service is gone too; a failed deletion keeps the App deleting and is retried with the rest of its cleanup. A clean stop drains every service the same way (stop the Instances, then unadvertise and clear the serve config) but keeps the definitions, so each comes back at the same address at the next start. Either way, requests arriving between the Instance's exit and the unadvertise get Serve's 502, and an open WebSocket gets no close frame (see the plan's [known limits](docs/plans/tailscale-service-mesh.md#known-limits)). The first requests to a new service can hang for about 35–45 seconds while its certificate is issued.

A Worker can choose its service's tags in place of the `serviceTags` with `organism: { tailscale: { tags: ["tag:shop"] } }` on its props. Its App's Commit carries them, and `GET /apps/{name}` and `organismctl app show` report them under the Worker. Changing them redefines the service in place, without restarting the App's Instance. Each must be a `tag:name`, which `alchemy plan` and organismd both check; an Organism without Tailscale refuses them, as does a Worker with `workersDev: false`. Every tag a Worker uses must be owned by the node's tag in the policy, with approval and grant rules of its own like `tag:organism-svc`'s below; a tag the client can't apply fails the service's definition, not the deploy. A Worker's own tags don't isolate it from the App's other Workers: Serve forwards the client's `Host` unchanged and names no Service, so the App's router can't tell which service a request arrived on, and a tailnet client that can reach any of an App's services can reach every Worker of the App. Put Workers that need separate trust in separate Apps, by not joining them with service bindings ([ADR 0019](docs/adr/0019-app-workers-share-one-trust-boundary.md)).

Workers joined by service bindings deploy as one App, sharing its Instance, so its Tailscale Services all proxy to that one Instance and are kept, drained and deleted under the same rules. Every App, a single-Worker App included, gets a router, generated into its App Config as the `__organism-router` service (no `organism-router` script is deployed). It receives the App's public socket and routes by `Host`: an exact public hostname first, then a Worker's Tailscale Service label (its script name, if it has a service), and every other request to the default Worker, the anchor, whose script is the App's name and which keeps its Durable Objects. It also applies each Worker's Access gate, replacing any client-supplied `Cf-Access` identity, enforces `limits.maxRequestBodyBytes` (default and maximum 1 GiB) and returns a Worker's own WebSocket upgrades untouched. Without Tailscale the names only route, behind your own ingress, which must keep the client's Host. A script name with a service is unique across the Organism's App names and services, so organismd refuses (409) a Commit taking one another App holds. Cron Triggers are native scheduled bindings to each Worker, not a router fan-out. `organismctl status` prints a row for each service, and `organismctl app show` a block for each Worker. A service a Commit drops is deleted at the next pass, but only while organismd keeps running; one dropped across a restart stays defined until you delete it in the admin console.

Set `apiService` to also serve the Organism API over the tailnet as the API Service, `svc:<apiService>`, at `https://<apiService>.<tailnet>.ts.net`. It has no default, and organismd refuses to start when it is set without `api.listen`, since the service proxies HTTPS 443 to that TCP API. Every request through it still needs an API token, so point Alchemy's `ORGANISM_URL` at the service URL and keep the token. organismd defines and advertises it the way it does an App's service, but serves it by proxying to `api.listen`, not to an Instance. It carries the `apiServiceTags`, which are required with `apiService` and never fall back to the `serviceTags`, so the tailnet's grants to the API stay separate from its grants to the Apps, and a comment naming the Organism's API, which marks it as organismd's; a service of that name organismd didn't define is a `conflict` and left alone. No App may take its name: creating one answers 409. `GET /status` reports it under `tailscale.apiService` (name, URL, state and error, the same states as an App's service), and `organismctl status` prints an `API Service:` line. organismd never deletes its definition; after unsetting `apiService`, delete `svc:<apiService>` in the admin console if you no longer want it.

### Gate a Worker's tailnet ingress

Set a stock `Cloudflare.Worker`'s `access: { policies: [...] }` to narrow who can reach that Worker over the tailnet. For example, `access: { policies: [{ decision: "allow", include: [{ email: { email: "sam@example.com" } }] }] }` allows that Serve login if tailnet grants already permit reaching the App. Local `Cloudflare.Access.Policy` and `Cloudflare.Access.Group` declarations can share rules. This is not Cloudflare Access or an Organism API token; it does not issue JWTs or admit public traffic. The App is still the trust boundary, and internal bindings are not gated. See [ADR 0022](docs/adr/0022-worker-access-policies.md) for the supported policy and capability forms.

Gated Apps require Landlock and loopback ingress. Landlock confines Instances, not other host processes. Any process on the host that can reach an Instance's port can forge `Tailscale-User-*` headers. Trust the host and fence Instance ports from other local users with host firewall rules; do not expose them through an unsanitized proxy.

The router returns Worker-owned WebSocket upgrades untouched, including for gated Workers.

### Prepare the tailnet

organismd edits neither the tailnet policy nor its devices; the operator sets both up once:

1. **Policy.** An OAuth client can only mint a key with a tag that a tag it holds owns, so `tag:organism` owns itself and every service tag. The approval and grant rules key on the service tag, so they cover every current and future App's service with no per-App edit (Tailscale documents tag-based approval and grants for Services in its [Kubernetes operator RBAC reference](https://tailscale.com/docs/kubernetes-operator/reference/rbac)):

   ```jsonc
   "tagOwners": {
     "tag:organism": ["tag:organism"],      // the node's tag, owned by itself
     "tag:organism-svc": ["tag:organism"]   // each service tag, owned by the node's tag
   },
   // approve a tag:organism node as the host of any tag:organism-svc service
   "autoApprovers": { "services": { "tag:organism-svc": ["tag:organism"] } },
   // let members reach every tag:organism-svc service over HTTPS
   "grants": [{ "src": ["autogroup:member"], "dst": ["tag:organism-svc"], "ip": ["443"] }]
   ```

   An App whose stack sets its own `tailscale.tags` needs each of them in `tagOwners` owned by `tag:organism`, plus an `autoApprovers.services` entry and a grant like `tag:organism-svc`'s. Without an approval rule, approve the node as the service's host in the admin console's Services page.

   The API Service carries the `apiServiceTags` instead, so it needs rules of its own: `tag:organism` owns each of them, an `autoApprovers.services` entry approves `tag:organism` as their host, and a grant names only those who may reach the API, such as `{ "src": ["group:operators"], "dst": ["tag:organism-api"], "ip": ["443"] }`. API tokens still guard every request.

2. **OAuth client.** In the admin console, create an OAuth client with only the `auth_keys` and `services` write scopes, holding only `tag:organism` (the node's `tags`). It needs no `devices:core` scope: organismd never reads or deletes devices. Put its secret in `ORGANISM_TAILSCALE_CLIENT_SECRET`; the client ID isn't needed.

3. **Config.** Add the `tailscale` section above, with `tags` and `serviceTags` matching the policy, and start organismd. `organismctl status` should show the node `Running` with its MagicDNS suffix.

### Read a service's state

`organismctl status` lists each App's service, state and URL (with its error, if any), `organismctl app show APP_NAME` adds them to the App's settings, and `GET /apps/{name}` reports them under `tailscale`. In a stack, `app.url` is the service's `https://<app>.<tailnet>.ts.net` URL, `app.port` is the Instance's public port the service proxies to, and the App's `tailscale` attribute holds the service's name, URL and state as organismd reported them at the end of the deploy. On an Organism without Tailscale, `app.url` is `http://127.0.0.1:<port>`, for an external ingress to front, and there is no `tailscale` attribute. `app.port` and `app.url` are as of the last deploy: a Roll, or a restart that finds the Instance's port taken, moves the Instance to a new port without one, so read the current port from `GET /apps/{name}` (`port`) or `organismctl app show APP_NAME`. A Replacement is a new App, so it gets a new service URL.

| State              | Meaning                                                                                                                         | What to do                                                                                         |
| ------------------ | ------------------------------------------------------------------------------------------------------------------------------- | -------------------------------------------------------------------------------------------------- |
| `defining`         | organismd hasn't defined the service yet                                                                                        | wait; it settles within a pass                                                                     |
| `awaitingApproval` | defined, served and advertised, but the tailnet hasn't approved the node as its host                                            | check the `autoApprovers.services` rule for the service's tags, or approve it in the admin console |
| `serving`          | approved; reachable from devices the grants allow                                                                               | nothing                                                                                            |
| `conflict`         | a service of that name exists that organismd didn't define (its comment isn't organismd's marker), so organismd leaves it alone | delete that service in the admin console, or pin the App's `name` to another                       |
| `error`            | the definition or `tailscaled` failed; the error says why, and organismd retries                                                | fix the cause, often a tag the client can't apply (step 1)                                         |

None of these fails a deploy: `alchemy deploy` waits up to 30 seconds for a new service to be approved, then succeeds and prints a warning naming the App, the service and its state when it is still `awaitingApproval`, or is `conflict` or `error`. Apps behind a service receive Serve's `Tailscale-User-Login`, `Tailscale-User-Name` and `Tailscale-User-Profile-Pic` headers along with `X-Forwarded-For`, `-Host` and `-Proto`.

**Without Tailscale, an App is reachable only on its Instance's loopback port.** If Tailscale is later removed from the config, organismd still restores the App, but only an external ingress pointed at `127.0.0.1:<port>` reaches it, and that ingress must follow the port after each Roll.

**Losing the node's state (the data directory, or `<dataDir>/tailscale`) makes the next start join as a new device.** The old device is tagged and not ephemeral, so it stays in the tailnet, offline, and the new one's hostname gains a `-N` suffix. organismd can't delete it (the client has no `devices:core` scope); remove the stale device in the Tailscale admin console, then rename the new one if you want the plain hostname back. The services keep their definitions and addresses, and the new node hosts them once approved.

## Serve Apps publicly

A Worker can opt into public hostnames. organismd runs [`cloudflared`](https://developers.cloudflare.com/cloudflare-one/connections/connect-networks/) and [Pingap](https://github.com/vicanso/pingap) itself, only while it holds the Bucket lease: the tunnel carries each request from Cloudflare's edge to Pingap on a loopback port, and Pingap routes it by `Host` straight to the App's Instance. Add a `public` section to the config:

```jsonc
"public": {
  "domains": ["apps.example.com"],                 // each App's hostname is one label under one of these
  "tunnelTokenFile": "/run/credentials/organismd/tunnel-token", // the tunnel's token, mode 0600
  "pingap": { "listen": "127.0.0.1:8090" },        // loopback, outside `portRange`
}
```

Set up once, outside organismd:

1. **Binaries.** Put `pingap` 0.15 or newer and `cloudflared` 2025.4.0 or newer (the first with `--token-file`) on organismd's `PATH`. organismd refuses to start without them.
2. **Tunnel.** Create a remotely-managed Cloudflare Tunnel. In its public hostname (ingress) settings, send `*.<domain>` to `http://<pingap.listen>` for each domain, followed by a final catch-all answering `http_status:404`.
3. **DNS.** Add a proxied wildcard record, `*.<domain>` as a CNAME to `<tunnel id>.cfargotunnel.com`, for each domain.
4. **Token.** Write the tunnel's token to a file owned by organismd's user with mode 0600, and name it in `tunnelTokenFile`; organismd refuses a token file anyone else can read. Never put the token in the config or the environment. Under systemd, `LoadCredential=` can supply it, as it can the secrets identity (`organism-secrets-identity`).

In a stack, a Worker's stock `domain` prop gives it public hostnames, as it does on Cloudflare: `domain: "shop.apps.example.com"`, or `domain: { name: "shop.apps.example.com", aliases: ["www.apps.example.com"] }` for more than one. Each must be exactly one label under one of the `domains`, so the wildcard record and certificate cover it (list a deeper domain to allow deeper names); `redirects` and zone props are refused. The Worker's `url` is then `https://<domain name>`, and its `urls` and `domain` attributes list them all. The App's Commit carries each Worker's hostnames, and organismd refuses them on an Organism without a `public` section, outside the domains, or when another App holds one. Changing them rewrites the App's routes without restarting its Instance. `GET /apps/{name}` and `organismctl app show` report each Worker's hostnames and URLs, and `organismctl status` prints a `Public:` line with Pingap's and `cloudflared`'s state.

A Roll waits until Pingap proxies to the new Instance before the old one hands off, and deleting an App stops its Instance while its route stays, so the requests it accepted reach their clients, then removes the route. Pingap overwrites `X-Forwarded-For` with Cloudflare's `Cf-Connecting-Ip` and sets `X-Forwarded-Proto: https`, sets the Tailscale identity headers (`Tailscale-User-Login`, `-User-Name`, `-User-Profile-Pic`, `Tailscale-App-Capabilities`, `Tailscale-Headers-Info`, `Tailscale-Funnel-Request`) to empty values so no public client can forge one, and passes every other client header through. A Worker should treat an empty `Tailscale-User-Login` as no caller. organismd applies no rate limits; configure them at Cloudflare's edge.

## Manage an existing App

Use the App's name from `organismctl status`:

```sh
organismctl app show APP_NAME          # settings, Instance, ownership, and cleanup state
organismctl app show APP_NAME --json   # full API response, including Instance environment values
organismctl app config APP_NAME        # committed configuration, Version, and Artifact as JSON
organismctl app update APP_NAME --memory-mb 512
```

Updates leave unspecified fields unchanged. Limits apply to the App's Instance; `--memory-mb auto` clears the explicit limit and restores automatic budget sharing. The App `env` is a whole-field replacement: repeat `--env KEY=VALUE` for every variable to keep. On workerd it is compatibility metadata stored with the App, not Worker bindings or process environment ([ADR 0027](docs/adr/0027-commit-rolls-the-app-config.md#managed-app-settings)). `--clear-env` removes all of it. `show` and `update` print a summary by default (environment keys only), or the API response with `--json`. `config` prints pretty JSON by default, or compact JSON with `--json`. For an App of several Workers, `config` shows only the Worker deployed last; `app show --json` lists every Worker of its last Commit under `workers` (`role`, `script`, `artifact`), and `GET /apps/{name}/workers` adds each Worker's committed config.

A change to an App's memory or `env` **Rolls** it without stopping it, as does every Commit: workerd reads its config only at startup ([ADR 0023](docs/adr/0023-stock-workerd-in-cluster-mode.md)), so an Instance of the next generation starts beside the old one in the other Slot, with its own data directory and port and the App's full memory share, so the host briefly runs over its memory budget. Once the new Instance is ready (it announces every listener and answers `/ready`), the change is recorded with the new Instance's generation and port in one Registry write, the Tailscale Service moves to the new port, and the old Instance gets SIGTERM, hands its Durable Objects over, and its data directory is deleted. Requests keep reaching the old Instance until then; one that arrives just as Serve switches over can get a 503, and an external ingress must follow the App's new `port`. An Instance killed without SIGTERM leaves its objects unavailable until its 20-second ownership lease expires. A new Instance that doesn't become ready within `rollTimeoutSeconds` (default 120) is stopped, the change is not applied, and the old Instance keeps serving its configuration, also across a crash or daemon restart. The update then fails, saying so, and status reports the failed Roll under the App's `roll` (`state: "failed"`) until a later change Rolls the App or returns it to the configuration its Instance runs. While a Roll runs, status lists both Instances and reports `roll` with `state: "rolling"` and `overcommitMb`, the memory the two Instances hold over the budget.

```sh
organismctl app update APP_NAME --env RUST_LOG=warn
organismctl app update APP_NAME --memory-mb auto --clear-env
organismctl app rotate-storage-credentials APP_NAME  # new storage key swapped in place, old one revoked
organismctl app delete APP_NAME        # type the exact App name to confirm
organismctl app delete APP_NAME --yes  # explicit confirmation for automation
```

**Each workerd Instance has a hard memory Ceiling.** From `budget.memoryMb`, subtract Apps with explicit `memoryMb` and divide the rest evenly among the other Apps. Each Instance receives its Ceiling at launch. Changing or clearing a committed App’s `memoryMb` Rolls it onto the new Ceiling; other Apps take their new shares the next time they start. During a Roll, the candidate gets its full Ceiling beside its predecessor. The kernel can OOM-kill an Instance that exceeds its cap; organismd logs `oom` and retries the acknowledged Commit after the normal crash backoff.

`limits.mode` defaults to `cgroup` and requires a delegated Linux cgroup v2 memory subtree. Use `limits.mode: "none"` for local development without enforcement (including on macOS); startup warns and `/status` reports the selected mode. `limits.maxRequestBodyBytes` caps request bodies at the router (default and maximum 1 GiB). Remove the retired `budget.placementWeight` and App/Worker `placementWeight` settings before upgrading; the retired `celld` and `containers` config sections are refused (see [Run an Organism](#run-an-organism)).

**A backup of an App's data, D1 included, is a copy of the App's whole Prefix.** There is no backup or export command, so back up an App's KV, D1, Queue, R2 and Durable Object data by copying every object under its Prefix, and restore the Prefix whole. The Prefix doesn't hold the App's Registry record, sealed secrets or Artifacts, which live under `_organism/`. Never put a lifecycle or expiry rule on an App's Prefix, beyond aborting incomplete multipart uploads: workerd's cluster mode keeps its ownership and lease records there.

**Deleting an App permanently removes its entire Prefix and persistent data, not just its running Instances. There is no keep-data mode.** Without `--yes`, deletion requires terminal input and an exact-name confirmation. The command displays the managing Stack/stage when known and reports success only after the API confirms cleanup is complete. A failed or timed-out DELETE can still have started irreversible deletion: organismctl checks the App once, reports pending cleanup and retry timing when available, and exits unsuccessfully without sending another DELETE. Check `app show` or `status` for subsequent progress.

All App commands accept `--socket PATH` (or `ORGANISM_SOCKET`) and `--timeout-seconds N` before or after the App subcommand. Each API request has a 60-second deadline by default; confirmation time is excluded, and a deletion failure's follow-up state check is capped at five seconds. Increase the deadline for a slow Roll or large Prefix cleanup: a Roll can take up to `rollTimeoutSeconds` (120 s by default), and organismd finishes it even if `app update` gives up waiting, so check `organismctl app show` for its `roll`.

Operator updates and deletion do not edit Alchemy state. For an App managed by Alchemy, change or destroy its Stack for lasting desired-state changes.

## Migrate from celld

Celld-era Apps are not converted in place: workerd refuses a disk already holding Durable Objects, and its storage format and object IDs differ ([ADR 0023](docs/adr/0023-stock-workerd-in-cluster-mode.md)). [`tools/organism-migrate`](tools/organism-migrate/README.md) is a separate workspace, not part of `organismctl`, and not a complete cutover tool: with the Organism, its celld fleet and workerd all stopped, it exports an App's legacy data (`export`), converts it into the workerd layout under the Bucket lease (`import`, which also publishes a versionless workerd Registry stub that reserves the App but starts no Instance), and checks the result read-only (`verify`). The Stack redeploy that Commits the App is a separate step.

Migration keeps the old data. Legacy celld objects, the Artifacts and an authenticated raw recovery copy of the original Registry record (`_organism/celld-backup/apps/<app>.json`) stay in the bucket. `organism-migrate prune` is a read-only preview of the exact celld LTX segment keys that could go; it has no apply mode. `organism-migrate rollback` restores the legacy Registry record offline, only for an App that was never deployed and only before its first workerd launch attempt; it is not a reverse sync, and it neither deletes keys nor copies newer workerd state back. See the tool's README for each command's arguments and preconditions.

## Deploy an App

### Provider distribution

`@wyattjoh/organism-alchemy` publishes TypeScript source for Bun consumers, including `src/runtime.ts`, which the Worker builder resolves relative to its own module. The package pins its Alchemy and Effect dependencies; consumers must keep their Effect overrides aligned. Configure the `@wyattjoh` scope to use `https://git.trex-neon.ts.net/api/packages/wyattjoh/npm/` and supply a package-read credential for private installs. Do not commit registry credentials.

Pushes to `main` run [Release Alchemy](.forgejo/workflows/release.yml) using the Forgejo-aware fork of release-please, pinned to a full commit in `wyattjoh/release-please` (not the GitHub-only upstream Action or the public npm package). Releasable Conventional Commits affecting `packages/alchemy` open or update a version/changelog PR. Merge that PR to create an `organism-alchemy-v<version>` release and publish its exact tagged source after formatting, lint, typecheck, unit tests, and a pack dry run. Only Alchemy is released; the private workspace and console are excluded. Breaking changes stay below 1.0 until deliberately promoted. The bootstrap SHA excludes history before this branch's package-distribution work.

Configure these repository Actions secrets before enabling releases:

- `RELEASE_PLEASE_TOKEN`: a Forgejo token able to read the private `wyattjoh/release-please` fork and read/write this repository's branches, tags, releases, PRs, issues, labels, and comments. The fork's exact least-privilege scope matrix is not independently verified; verify access with the bot identity and branch protection settings.
- `NPM_TOKEN`: a Forgejo credential with package read/write access for owner `wyattjoh`. The workflow creates an ephemeral `packages/.npmrc` (Bun reads the workspace root's, not the package's) referencing this environment variable and removes it on exit; no token is committed.
- `DEVENV_AGENTS_TOKEN`: the existing optional CI credential for the private devenv input, if required by your runner.

`publishConfig.registry` targets Forgejo rather than public npm. Already-published versions are skipped; registry authentication, transport, and server errors fail the job rather than being treated as a missing version. If publication fails after a release is created, rerun the workflow (or use `workflow_dispatch` on `main`) before merging another release PR. The publish job checks out the release tag's source but runs the publication scripts from the workflow's own commit, so a fix to them on `main` applies to an existing release. Never overwrite a published version. Publishing and a clean authenticated install must succeed before a consumer switches from its local provider link to the registry version.

A stack written for Cloudflare deploys to an Organism by swapping `Cloudflare.providers()` and `Cloudflare.state()` for `Organism.providers()` and `Organism.state()`, which keeps the stack's state in the Organism's bucket. Nothing else changes: the stack yields stock `Cloudflare.Worker` and `Cloudflare.Website.*` resources and returns their `url`. Each Worker is the deploy unit, as on Cloudflare: Workers joined by service bindings deploy together as one App, sharing its Instance, Prefix and data, named after its anchor Worker (the one no other Worker binds), and Committed atomically. This example assumes `alchemy.run.ts` and `worker.ts` are in `packages/alchemy/`, where the local provider and Alchemy dependencies are available (change the import path if you integrate the package into another project):

```ts
// alchemy.run.ts
import * as Alchemy from "alchemy";
import * as Cloudflare from "@alchemy.run/cloudflare";
import * as Effect from "effect/Effect";
import * as Organism from "./src/index.ts";

export default Alchemy.Stack(
  "Hello",
  { providers: Organism.providers(), state: Organism.state() },
  Effect.gen(function* () {
    const worker = yield* Cloudflare.Worker("Api", {
      main: "./worker.ts",
      compatibility: { date: "2026-09-01" },
      // Optional, organism-only, and ignored by Cloudflare's own providers.
      organism: { memoryMb: 256 },
    });
    return { url: worker.url, port: Organism.attributesOf(worker).port };
  }),
);
```

```ts
// worker.ts
export default {
  fetch() {
    return new Response("Hello from organismctl");
  },
};
```

With organismd running and its TCP API reachable, install the local package's dependencies and deploy the stack:

```sh
bun install --cwd packages --frozen-lockfile
cd packages/alchemy
export ORGANISM_URL=http://127.0.0.1:8081 ORGANISM_API_TOKEN=...
bun ../node_modules/alchemy/bin/cli.js deploy --stage dev --yes  # prints the stack's url and port
curl http://127.0.0.1:PORT/
```

Instead of exporting credentials for each deployment, configure an **Organism** provider in an Alchemy profile from a directory containing your `alchemy.run.ts`:

```sh
bun ../node_modules/alchemy/bin/cli.js profile create strix
bun ../node_modules/alchemy/bin/cli.js profile edit --profile strix --add Organism
bun ../node_modules/alchemy/bin/cli.js deploy --profile strix --stage dev --yes
```

The prompts collect `url` (the TCP API URL) and `apiToken` (masked). For non-interactive setup, add `--method stored --set url=https://organism.example --set apiToken=env:DEPLOY_TOKEN` to the edit command, with `DEPLOY_TOKEN` already in the environment; avoid putting tokens directly on the command line. Alchemy owns profile storage and permissions, and `profile show` masks the token. `ALCHEMY_PROFILE=strix` also selects the profile. A complete `ORGANISM_URL` / `ORGANISM_API_TOKEN` pair overrides it, including values from `--env-file`; a partial pair never mixes with stored credentials. In CI, set both environment variables: Alchemy does not use stored profiles there.

For the console, configure the profile from `packages/console`, then run `bun run deploy --profile strix --stage dev --yes`. Its Worker receives the selected URL as a plain binding and the token as an App secret, not in its Artifact. Set `ORGANISM_RUNTIME_URL` when Instances need a different API address (for example `http://127.0.0.1:3004` on Strix); it changes only the Worker's binding, not the deployment profile's URL. Without it, the profile URL must be reachable from **both** the deploy machine and the Organism's Instances. Profiles do not open SSH tunnels or retrieve remote credential files; exposing the API safely (for example on a private network) remains the operator's responsibility.

A Worker's `url` is its public hostname when it has a `domain` (see [Serve Apps publicly](#serve-apps-publicly)), else its Tailscale Service URL, else, for the App's anchor Worker only, `http://127.0.0.1:<port>`, its Instance's loopback port, as of the last deploy; a request there with a Host naming no Worker reaches the anchor, so the App's other Workers have no loopback `url`. Without Tailscale, put your own ingress in front of that port for other clients, and have it follow the port after each Roll (`GET /apps/{name}` reports the current one). `workersDev: false` keeps a Worker private, reachable only through service bindings, except that a routed App's anchor still serves the Hosts naming no Worker, and any of the App's services reaches it (ADR 0019). `Cloudflare.Worker.URL` (in `env`, or `VITE_PUBLIC_URL: Cloudflare.Worker.URL` for a Vite site) resolves before the build to the URL the Worker will be served at; it is refused for a Worker with no URL of its own. The optional `organism` key on a Worker's props sets App-wide settings (`memoryMb`, `nodeEnv`, the App's `env`, compatibility metadata stored with the App, not a process environment), which any Worker of the App may set but two may not set differently, and the Worker's own `tailscale.tags`. `Organism.attributesOf(worker)` reads a deployed Worker's App, anchor flag, Version, port, service and public hostnames.

`Cloudflare.Website.Vite` (TanStack Start, React Router and Vite SPAs), `Cloudflare.Website.Foldkit`, `Cloudflare.Website.EffectUI`, `Cloudflare.Website.Astro` and `Cloudflare.Website.StaticSite` deploy too, built by Alchemy's own source providers and collapsed into the one module workerd runs; a site with no server output deploys as an asset-only Worker. Astro needs `@alchemy.run/frontend-frameworks` (the same version as `alchemy`) and `astro` 7, and its build sees only plain vars. Redacted values are never made available at build time, even with a public prefix. Other Website kinds are refused at plan time, naming the kind.

A deployed Worker never moves to another App, whose Prefix doesn't hold its data: a plan whose bindings would join two deployed Apps, or split one, is refused, naming the Workers and the binding. Removing a Worker from the stack detaches it from its App at the App's next Commit, and destroying the App's last Worker deletes the App. Destroy the stack with `bun ../node_modules/alchemy/bin/cli.js destroy --stage dev --yes`; destroying an App removes its Prefix and its data. The provider is not a Cloudflare API emulator: unsupported bindings and features are refused, often at plan time. See [the provider package](packages/alchemy) and [ADR 0013](docs/adr/0013-worker-is-the-deploy-unit.md) for the integration boundary.

Known limitations of the pinned stock workerd and Alchemy, tracked as follow-ups and run as expected failures in the stack tests (see [the provider package](packages/alchemy/README.md#known-limitations)): workerd's Assets service answers a Range request with 200 and the full body, not 206 (INFRA-482); native Worker `console` output is not ingested into organismd's log (INFRA-483); and `alchemy plan --detailed` can display raw or JWK `SecretKey` props (INFRA-466), so avoid it for stacks that declare them.

### Migrating from `Organism.App`

`@wyattjoh/organism-alchemy` 0.5 removes `Organism.App`. Upgrade organismd first: it refuses the old App fields and Commit shape, but keeps serving every App created the old way, with its old Tailscale Services and public hostname, until that App's first new Commit. Then move each stack over, keeping its App's Prefix, data and Durable Objects:

1. Delete the `Organism.App` declaration, and return the Worker's own `url` (or read `Organism.attributesOf(worker)`) instead of the App's attributes.
2. Pin the old Primary Worker's `name` to the old App's name (`organismctl status` lists it), so it becomes the anchor of an App of that name. Leave its other Workers' names as they were; their script names were already their `workerName`s.
3. Move the App's props onto the Worker:

   | `Organism.App` prop | On the Worker |
   | --- | --- |
   | `name` | the anchor Worker's `name` |
   | `memoryMb` | `organism: { memoryMb }` |
   | `env` | `organism: { nodeEnv }` |
   | `tailscale: { tags }` | `organism: { tailscale: { tags } }`, on each Worker with a service |
   | `public: { hostname }` | `domain: hostname` (`public: {}` used `<app>.<first domain>`: name it explicitly) |
   | `workerServices` | implicit: every Worker with `workersDev` on (the default) has a service named after its script; set `workersDev: false` on the ones that had none |

4. Review `alchemy plan --adopt` first, confirming the existing App name, Prefix and actual primary script stay unchanged. Then run `alchemy deploy --adopt`. The anchor finds the App owned by the old `Organism.App` resource and takes it over. Without `--adopt` the plan fails, naming the App and the flag.

The old provider could record a generated primary `workerName` and namespace identifiers even though organismd actually deployed that primary under the App's name. Pinning it to that App name preserves its existing script and Durable Objects; it is not an ordinary rename. Provider releases 0.5.0 and 0.6.0 incorrectly refuse this case: use a release containing the legacy-primary compatibility fix before migrating such a stack. The fix permits the mismatch only when the same stack/stage's persisted Worker identity and exactly one legacy App row prove that its primary references that old Worker name and its recorded App name equals the new valid pin. Planning and reconcile both check the evidence. A cohost, wrong App, missing or ambiguous evidence, or an already-migrated Worker receives no exception. Stop on a refusal; do not delete or fabricate state to bypass it.

The same deploy drops the `Organism.App` row from the stack's state without touching its App: the package keeps a provider for such rows that never deletes an App, since the row goes because the package removed the resource, not because you chose to delete the App. If no Worker took the App over, the deploy warns, naming it; adopt it later, or delete it with `organismctl app delete <name>` once its data is no longer needed.

A Worker Service the old App named differently from its Worker's script name now goes by the script name.

Known gaps in 0.5 (see ADR 0013):

- A routed Worker with assets serves them first and ignores `runWorkerFirst`.
- A routed asset-only Worker ignores its bindings at runtime.
- The 5-minute wait for a root of a multi-root App that never arrives is untested.
- An interrupted destroy can leave an App behind.
- A Worker that doesn't Commit its App (a callee, or a root a deploy leaves unchanged) records the App's Version and port as of before that deploy's Commit; its `url` is current.
- Ordinary changes to a deployed Worker's pinned `name` are now refused in both planning and reconcile to avoid stranding Durable Object data. Only the proven legacy-primary alias correction described above is allowed.

## Console

`packages/console` is a public, read-only console. Its `ConsoleLive` Durable Object consumes organismd's authenticated `GET /events` NDJSON stream and broadcasts redacted status and committed App configs over `/api/live` WebSockets. All viewers share one upstream connection; configs are fetched only when an App's committed Workers change. Browser reconnects receive complete snapshots and retain the last data with a reconnecting indicator.

App changes trigger snapshots immediately. organismd samples Instance diagnostics (cgroup memory and CPU, OOM kills, readiness) every five seconds while the feed has subscribers. No browser or Durable Object polls `/status`. The event endpoint is private, like the rest of the daemon API; only the console's existing public schemas cross into the browser.

Upgrade organismd before deploying this console: it requires `/events`. Then, from `packages/console`, set `ORGANISM_URL` and `ORGANISM_API_TOKEN` (an observer token, `organismctl token create --name console --observer`) and run `bun run deploy`; the console answers on its App's service URL, or its Instance's loopback port without Tailscale. The profile or `ORGANISM_URL` selects the deploy-machine endpoint; `ORGANISM_RUNTIME_URL`, when set, selects the Instance-reachable endpoint. The API token remains an App secret. Deployment runs through Varlock using `packages/console/.env.schema`. Keep values or 1Password references and plugin initialization in a gitignored `.env.local`; leave the URL/token pair unset to use an Alchemy profile. Alchemy builds the bound Website during deployment.

For fixture-only development, run `bun run dev`; Vite serves the same WebSocket protocol without a daemon. Open `/?app=sample` to explore the App map above a focused Worker graph. Select a Worker in the map or follow neighbouring Worker links; `?worker=<script>` preserves focus in the URL, and an absent or removed script defaults to the anchor. Single-Worker Apps show their inputs and bindings without a map. Run console checks with `bun run lint`, `bun run typecheck`, and `bun run test`.

## Agent skills

- [`skills/setup-organism`](skills/setup-organism/SKILL.md) provides `/setup-organism` (Codex: `$setup-organism`), an opt-in setup workflow that inventories an Alchemy project's Cloudflare dependencies, proposes compatible provider swaps, and configures the approved target without deploying or migrating data.
- [`skills/organismd`](skills/organismd/SKILL.md) guides agents through deploying an App, including local provider integration, plan approval, verifying the App at its URL, and safe recovery. Its bundled references cover daemon prerequisites and optional features.

The website serves the same files: `npx skills add https://organismd.dev` installs them once it is deployed. [`website/`](website/README.md) holds its source, and `.forgejo/workflows/website.yml` deploys it.

Install or load these directories using your agent harness's skill support; setup uses the companion `organismd` skill for provider constraints.

## Develop

```sh
devenv shell
bun install --cwd packages --frozen-lockfile
lefthook install           # enable repository-owned pre-commit checks
cargo build
cargo test                 # integration tests need devenv's SeaweedFS service
bun run --cwd packages/alchemy format:check
bun run --cwd packages/alchemy lint
bun run --cwd packages/alchemy typecheck
bun run --cwd packages/alchemy test
```

Run `devenv test` to start SeaweedFS and run Rust formatting, Clippy, Oxfmt, Oxlint, type checking, and all tests, including real Alchemy stack tests. Lefthook checks staged Rust and Alchemy files before commits. The daemon and its tests also build and run on macOS, where the daemon needs `sandbox.mode` `none` and the tests pick it on their own, with one further difference: workerd Instances don't die with an organismd that is killed or crashes (macOS has no parent-death signal, so look for leftover `workerd` processes after an interrupted run). `git commit --no-verify` bypasses hooks in an emergency, and `lefthook uninstall` removes the installed shims without removing the configuration. Alternatively, run `devenv up` in one terminal and `cargo test` inside `devenv shell` in another. SeaweedFS replaces MinIO in tests, CI and devenv. On strix, the prod organism fences loopback ports 31000-31255, so run tests with `ORGANISM_TEST_PORT_RANGE=30000-30999`. Read [AGENTS.md](AGENTS.md) and the relevant [path-scoped rules](.claude/rules/) before changing code.

## Dependency updates

Renovate runs as the `renovate` bot from `.forgejo/workflows/renovate.yml`, weekly on Mondays at 06:00 UTC and on manual dispatch; its policy is `renovate.json5`. Updates are review-only, with no automerge and no lockfile maintenance.

Checking a box in the bot's open Dependency Dashboard, or in an open bot PR that targets `main`, starts a run only when `wyattjoh` checks it; bot edits never retrigger the job. The job uses the inherited user secrets `RENOVATE_TOKEN` (the bot's PAT) and `RENOVATE_GITHUB_COM_TOKEN` (public GitHub lookups), and the bot needs write access to the repository.
