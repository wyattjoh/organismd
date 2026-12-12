# organismctl

Run several [celld](https://github.com/denoland/celld) applications side by side on one host. organismctl supervises their processes, divides the host's resources between them, confines each one to a Landlock sandbox, and puts each one behind its own Tailscale Service or a loopback port of its own, and, if it opts in, a public hostname through Cloudflare Tunnel. Deploy Workers through [Alchemy](https://alchemy.run/) without managing a separate celld Fleet, bucket layout, or listener for each application.

This repository contains **organismd** (the daemon), **organismctl** (its command-line client), and a local Alchemy provider package in [`packages/alchemy`](packages/alchemy). The provider package is prepared for distribution as Bun-only TypeScript source through the private Forgejo npm registry.

## How it works

An **App** owns one celld **Fleet**, one **Prefix** in a shared bucket, and exactly one **Node** (a celld process). A Node is `<app>.<generation>` with its own data directory under `<dataDir>/apps/<app>/nodes/<generation>` and a loopback public port, both of which `organismctl status` reports (`<app>/<generation>` and `PUBLIC`; `generation` and `publicPort` with `--json`). The App's Registry record keeps the generation and port. A crash restart, a Commit and a daemon restart keep the Node's generation, data directory and port; only a Roll starts a new generation, on a new port. If something else took the port while a Node was down, it starts on a new one, which status shows and the Registry record then keeps. Each App's view also reports its Node's current port as `port`, which an App's Tailscale Service proxies to and an external ingress can follow. organismd never sits in an App's request path. An App's KV, D1, Queue, R2, and Durable Object data stay under its Prefix; binding the same named resource from two Apps does not share their data. Unless the config scopes them (see [Scope storage credentials](#scope-storage-credentials)), all Apps use the same bucket credentials, so this is not a per-App IAM boundary. Every Node runs in its own Landlock domain, which keeps it out of organismd's credentials, other Apps' data directories and Nodes, and the TCP API (see [Sandbox Nodes](#sandbox-nodes)).

Alchemy builds a Worker into an **Artifact** and stages it with organismd. Its App **Commits** all its Workers as one generated workerd Config. The first Commit starts the App, and later Commits Roll it onto the other Slot ([ADR 0027](docs/adr/0027-commit-rolls-the-app-config.md)). organismd keeps the App **Registry**, staged Artifacts, Alchemy state, and sealed Commit bindings in the same bucket under `_organism/`. A **Bucket lease** prevents two daemons from owning that bucket at once; a **Stack lease** prevents concurrent Alchemy deployments of one stack and stage from interleaving their state changes. A replacement host can restore the Organism from the bucket.

The provider supports Workers, Durable Objects, KV, D1, R2, Queues, Cron Triggers, static assets, and registry-backed containers (experimental). The Worker is the deploy unit: Workers joined by service bindings (`bindWorker`, `Fetch`, or a Worker in `env`) are one App, sharing its Node and data, and the App is named after its anchor Worker. An App with more than one Worker gets a generated router, and each Worker has a Service name of its own, its script name, unless its `workersDev` is off (see [Join a tailnet](#join-a-tailnet)). For the domain terms and design trade-offs, see [CONTEXT.md](CONTEXT.md) and the [architecture decisions](docs/adr/).

## Nix packages

Build organismctl and its matched stock celld on x86_64-linux through the [distribution flake or ordinary package imports](docs/nix.md). The distribution build is independent of the development shell; source-release access and daemon runtime prerequisites still apply.

## Run an Organism

Use the repository's [devenv](https://devenv.sh/) shell for the pinned Rust toolchain and celld binary. organismd runs its Nodes in a Landlock sandbox by default, which needs Linux with Landlock ABI 9 (Linux 7.1 or newer, with `landlock` among the kernel's LSMs); on any other host, including macOS, set `"sandbox": { "mode": "none" }` (see [Sandbox Nodes](#sandbox-nodes)). You need an existing S3 bucket and credentials with permission to read, write, list, and delete objects and to perform conditional writes. Destructive App cleanup also requires strongly consistent LIST and HEAD results after writes and deletes: an empty LIST is how organismd confirms a Prefix is gone, and HEAD confirms each batch makes deletion progress. LIST key ordering is not required. AWS S3 general-purpose buckets and the local SeaweedFS test service provide this; eventually consistent LIST backends cannot safely confirm cleanup. For an S3-compatible store, set `endpoint` and `region` as appropriate; without `endpoint`, organismd uses AWS S3.

celld qualifies Amazon S3, Cloudflare R2, Tigris, Google Cloud Storage and Azure Blob Storage; it qualifies neither MinIO nor SeaweedFS for production (MinIO passes its storage test but is unqualified; celld doesn't mention SeaweedFS), so organismd supports them (and `prefix` storage credentials on them) for home labs and testing.

Create `organism.jsonc` (choose your own bucket and addresses):

```jsonc
{
  "bucket": "my-organism-bucket",
  "region": "us-east-1",
  "api": { "listen": "127.0.0.1:8081" },
  "celld": { "version": "0.6.3" },
  "budget": { "memoryMb": 4096, "placementWeight": 8 },
  "secrets": { "identityFile": "/run/secrets/organism-identity" },
  "storageCredentials": { "mode": "prefix", "backend": "aws" },
}
```

`storageCredentials` gives each App's Nodes credentials that reach only the App's Prefix; on MinIO or SeaweedFS set `backend` to `minio` or `seaweedfs`, and see [Scope storage credentials](#scope-storage-credentials) for the admin identity each backend needs. `prefix` mode keeps each App's key encrypted to the age identity in `secrets.identityFile` (a 0600 file, from `age-keygen`). A fresh install must choose: with `storageCredentials` unset and no App in its Registry yet, organismd refuses to start, naming `prefix` with each backend, `bucketPerApp` with `r2`, and `shared`.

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

`create` prints the token's value alone on stdout, once. A **deploy** token's Scope is one Alchemy stack and its stages, each exact or a prefix ending in `*`: it reaches only Apps those stages manage (an App's `managedBy`, recorded by the deploy that created it), their State and Stack leases, and content-addressed Artifacts, and must present a Stack lease of its Scope on every request that changes an App. It creates, deletes or runs `celld` operator commands only with `--allow create`, `delete` or `operator`, and `--app PATTERN` limits the names a create may take. Its `GET /status` lists only its Apps, and everything else, `/events` included, is 403. An **observer** reads status, events, and Apps' views and Workers. An **admin** token reaches everything. `ORGANISM_API_TOKEN` in organismd's environment, if set, is a break-glass admin token. An App no stack manages (created by an operator, or before leased creates) is an admin's alone; bind it to its stack with an admin's `alchemy deploy --adopt`. Give each repository's CI its own deploy token, and the console an observer token. Public hostnames are not limited per token yet (PRO-480).

Each App's Node serves it on a loopback port from `celld.portRange`, by default `{ "first": 20000, "last": 29999 }`, and keeps that port across restarts, since the App's Tailscale Service proxies to it. The range splits into blocks of four ports starting at `first`, one block per App: a public and an operator port for each of the two Nodes a Roll runs side by side, so a Roll alternates the App between its block's two slots. Keep the range below the kernel's ephemeral range (`sysctl net.ipv4.ip_local_port_range`, by default 32768-60999 on Linux): otherwise an outgoing connection can take a Node's port as its source port while the Node is down, and the Service would then reach whatever holds it. Under the sandbox organismd refuses to start with a range that overlaps it. The sandbox also keeps Workers from connecting to any port in the range on any host, not just loopback, so narrow it to what your Apps need (four ports each) and keep it clear of ports your Workers fetch from. The range may not include `api.listen`, and must hold at least one block, and a block for every App; when it runs out, creating an App is refused, and a Node that has to move reports the error in `organismctl status` until a block frees up. A Roll whose Node finds the other slot of its App's block taken fails and leaves the old Node serving.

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
cargo run -- app logs APP_NAME
```

The daemon's configuration is global; Alchemy supplies each App's Node settings. An age identity (`secrets.identityFile`, or `"secrets": {}` with the systemd credential `organism-secrets-identity`) seals native Commit bindings, Redacted State and scoped storage credentials. Remove the retired `secrets.listen` setting from older configs. organismd refuses to start with the identity in `ORGANISM_SECRETS_IDENTITY`. Container Apps additionally need a reachable rootful Docker or Podman engine, registry-pullable images, and `sandbox.mode` `none`: under the sandbox a Commit with containers is refused (409). See [AGENTS.md](AGENTS.md) for development-specific behavior and constraints.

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

On TCP, a deploy token must have `operator` and reach the App's Scope; observers cannot use these routes. An unbound resource returns 404, a Roll returns 409, and no acknowledged Instance returns 503. `operator.maxBodyBytes` limits management request bodies to 100 MiB by default; the underlying protocols may have smaller limits (for example, 25 MiB per KV value). Known-length uploads stream directly, while the daemon stages an unknown-length upload in a temporary file to enforce the ceiling before forwarding it. The old `organismctl celld` and `POST /apps/{name}/celld` are no longer available.

## Sandbox Nodes

Every Node runs in its own [Landlock](https://docs.kernel.org/userspace-api/landlock.html) domain unless the config sets `sandbox.mode` to `none` ([ADR 0011](docs/adr/0011-landlock-node-sandbox-and-public-endpoint.md)). A Node can read and write only its own data directory, read and run celld and the system libraries, read the host files name resolution and TLS need, connect to any TCP port except those in `celld.portRange` and the TCP API's, bind only its own two ports, and connect to none of its App's ports but the other slot's operator port, where a Roll's two Nodes peer (so a Worker can't reach its own Node's unauthenticated operator routes, though during a Roll it can reach the other Node's); it can't signal processes or reach abstract UNIX sockets outside its domain. It runs with `NoNewPrivs`, and with `HOME`, `TMPDIR` and its working directory inside its data directory.

```jsonc
"sandbox": {
  "mode": "landlock",            // default; "none" runs Nodes unconfined, with organismd's uid
  "readPaths": ["/opt/certs"],   // more paths every Node may read
  "apiApps": ["console"],        // Apps whose Nodes may connect to the TCP API
}
```

Under `landlock`, organismd refuses to start without Landlock ABI 9, with a `celld.portRange` overlapping the ephemeral range, with a `readPaths` entry that holds `dataDir` or one of organismd's own credentials (the secrets identity, the tunnel token, the API socket), or when `celld version` fails inside the sandbox. A Worker can't reach the TCP API unless its App is in `apiApps`; the console needs it, since its Worker reads `/events`. Container Apps are refused (409) under `landlock` until Nodes can reach the engine. `organismctl status` prints a `Sandbox:` line (with a warning under `none`), and `GET /status` reports `sandbox: {mode, abi}` and each Node's `sandboxed`.

When a Worker or celld fails on a denied path or port, read the denial from the kernel log: `journalctl -k` (or the audit log) records each one, since Nodes enforce their ruleset with Landlock's audit logging on. Add a path celld needs on your host to `readPaths`. The sandbox doesn't filter UDP or connections to LAN or tailnet hosts, and every Node still holds the shared bucket credentials (see the ADR's residual risks) unless [storage credentials are scoped](#scope-storage-credentials).

## Sealed State and rotating secrets

A workerd Commit sends each Worker's binding values by script and name. organismd stores an immutable age-encrypted set and records only its opaque reference in the App Registry. The values never become part of an Artifact or Config Version. There is no broker or App token; redeploy old brokered Apps with native binding values from their deployment inputs.

organismd seals every Redacted value in the Alchemy State it keeps (including a Worker's native binding values) with the secrets identity, so the bucket and its backups never hold them in plaintext ([ADR 0017](docs/adr/0017-seal-redacted-values-in-alchemy-state.md)). The identity therefore protects State too: keep its backup, since without it reads and deploys of stacks with secrets fail. An Organism without a `secrets` section refuses State holding a Redacted value.

After upgrading from a release that stored them in plaintext:

1. Deploy organismd. In the background it reseals the existing State in place; `organismctl status` shows `State reseal: running`, then `done`.
2. Run `organismctl status --json` and read `stateReseal.rotate`: each stack and stage, its Apps, and the names of the secrets that sat in plaintext.
3. Rotate each listed secret at its source (Doppler, `.env`, …) and run `alchemy deploy`; the entry clears once the stage no longer holds the old value. Rotate the daemon's `ORGANISM_API_TOKEN` too when a console carries it. The first deploy of each Worker with secrets after upgrading updates it once, since its secrets digest is now keyed.
4. Once a backup taken after the reseal is verified, forget the backup snapshots taken before it, and compact the storage (for SeaweedFS, `volume.vacuum`) so overwritten objects are gone.

## Scope storage credentials

In `shared` mode every App's Nodes hold organismd's own bucket credentials, which reach every other App's Prefix and organismd's state under `_organism/`. A fresh install has to choose a mode: while `storageCredentials` is unset and the Registry holds no live App, organismd refuses to start (`storageCredentials: unset on an Organism with no Apps yet; …`), naming the choices. An existing Organism, one with Apps, that leaves it unset keeps running in `shared` mode, as before, and organismd logs a warning at startup; set `"mode": "shared"` to keep that deliberately and silence the warning. On MinIO, AWS S3 and SeaweedFS, `prefix` mode gives each App credentials of its own that reach only its Prefix:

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

Before an App's first Node starts, organismd creates a MinIO user and canned policy for it through MinIO's admin API (both named `organism-<16 hex>` from the Organism's id and the App's name), granting `s3:GetObject`, `s3:PutObject`, `s3:DeleteObject` and `s3:AbortMultipartUpload` on `<bucket>/<app>/*` and `s3:ListBucket` on the bucket only for the `<app>/*` prefix. It then proves the key: it must write, read, list and delete inside the Prefix, and be refused writing `_organism/`, a sibling Prefix and the bucket root, reading and deleting under `_organism/` and a sibling Prefix, and listing the whole bucket, a sibling Prefix and `_organism/`. An App whose key fails is not created (or, when an existing Organism switches to `prefix`, stays on organismd's own credentials, below), and the key is removed again. organismd stores the key encrypted to the secrets identity in the App's secrets namespace (`_organism/secrets/<app>/<created>/storage-credentials.age`), so a restart or a new lease holder reuses it; `prefix` mode therefore needs the `secrets` section. Deleting an App removes its user and policy after its Prefix; should MinIO refuse, the delete fails and is retried with the App's cleanup backoff, and the stored key goes only once the key is revoked. See [ADR 0015](docs/adr/0015-per-app-storage-credentials.md). The admin identity needs MinIO's `admin:CreateUser`, `admin:DeleteUser`, `admin:CreatePolicy`, `admin:DeletePolicy` and `admin:AttachUserOrGroupPolicy`.

As it starts in `prefix` or `bucketPerApp` mode, after it takes the Bucket lease and before it restores any App, organismd checks the admin identity: it issues, probes and revokes throwaway credentials under the name `organism.startup-check`, which no App can have (an App name holds only lowercase letters, digits and dashes), and on R2 removes their bucket too. If any step fails it refuses to start, naming the store and the step, such as `storageCredentials: the startup check failed to issue throwaway storage credentials on MinIO at http://…`.

To replace an App's key, say after a suspected leak, run `organismctl app rotate-storage-credentials APP_NAME` (`POST /apps/{name}/storage-credentials/rotate`): organismd issues and proves a second key beside the App's, stores it, Rolls the App onto it, and revokes the old key once the old Node has stopped. The second key is, on MinIO, a second user, `organism-<16 hex>-1`, under the same policy (each rotation alternates between the two); on AWS and SeaweedFS, a second access key of the App's user (on AWS, any third key a rotation cut short left is deleted first, since a user holds at most two); and on R2, a second token of the App's name. A Roll that fails leaves the App, and the stored key, on the old one, and revokes the new. An App left on organismd's own credentials by a failed switch from `shared` (below) is issued a key of its own instead, and organismd's own simply stop being used. A rotation in `shared` mode is refused (409).

`GET /status` reports the mode and backend as `storageCredentials` (`{"mode": "prefix", "backend": "minio"}`), and `organismctl status` prints them (`Storage credentials: prefix (minio)`). Each App's view (`GET /apps/{name}`, `/status`, `/events`) reports `storageCredentials`: `state` is `shared` in `shared` mode, else `pending` before the App's key is issued, `issued` once it holds it, `revoking` while its delete revokes it, and `error` when issuing failed, with the last error as `error`; `organismctl app show` prints `STORAGE CREDENTIALS` and `STORAGE CREDENTIALS ERROR`, and `organismctl status` prints the error. Neither ever reports a key, a secret or an access key id.

### Switch an existing Organism from `shared` to `prefix`

No data is copied: each App keeps its Prefix and its Durable Objects, and only the key its Nodes hold changes.

1. Add the `secrets` section if the Organism has none, then the `storageCredentials` section above.
2. Restart organismd. As it restores the Apps, one at a time, it issues and proves each App's key and starts the App's Node on it, so no App is down longer than any restart takes.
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

`iam:PutUserPolicy` lets whoever holds the admin identity give those users any policy, so keep it confined to the `/organism/` path and out of every Node's reach (organismd never hands it to a celld process).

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

Each Worker gets a [Tailscale Service](https://tailscale.com/docs/features/tailscale-services) of its own, named after its script, `svc:<script>`, and reachable at `https://<script>.<tailnet>.ts.net` once the tailnet approves the node as its host, unless the stack sets the Worker's `workersDev: false` (as on Cloudflare, where `workersDev` gives a Worker its own `workers.dev` URL). An App's anchor Worker's script is the App's name, so a single-Worker App's service is `svc:<app name>`. organismd defines each service through the Tailscale API (HTTPS on 443, the Worker's own tags or else the `serviceTags`, and a comment naming the Organism and App, and the Worker Service for one not named like the App, which marks it as organismd's), serves it from `tailscaled` by proxying HTTPS 443 straight to the App's Node on `127.0.0.1:<port>`, and only then advertises it. When the Node's port changes, organismd moves the Serve target in place without redefining or unadvertising the service. The service stays advertised while its Node is unhealthy, so clients then get Serve's 502; the service's state reports approval, and the Node's `healthy` its health. organismd does this at every start, after every create or delete, and every 30 seconds, so every service comes back after a restart or on another host that takes the bucket over, and nothing else stays in the node's serve config or advertised services. A service of that name that organismd didn't define is left alone. Each App's view (`GET /apps/{name}`, `GET /status`, `organismctl app show` and `organismctl status`) reports each Worker's service name, URL and state: `defining`, `awaitingApproval` (defined, served and advertised, but the node is not yet approved to host it; organismd advertises it again on each pass until it is, since the node never re-checks a definition on its own), `serving`, `conflict` (someone else's service holds the name), or `error`, with the latest error. A service's state never fails an App's create, update or Commit. Deleting an App stops its Node while its service stays advertised and served, so the Node finishes the requests it already accepted and their clients receive the responses, while new requests get celld's 503 `{"draining":true}`; only then does it stop advertising and serving the service and delete the definition as part of the App's cleanup, so the DELETE succeeds only once the service is gone too; a failed deletion keeps the App deleting and is retried with the rest of its cleanup. A clean stop drains every service the same way (stop the Nodes, then unadvertise and clear the serve config) but keeps the definitions, so each comes back at the same address at the next start. Either way, requests arriving between the Node's exit and the unadvertise get Serve's 502, and an open WebSocket gets no close frame (see the plan's [known limits](docs/plans/tailscale-service-mesh.md#known-limits)). The first requests to a new service can hang for about 35–45 seconds while its certificate is issued.

A Worker can choose its service's tags in place of the `serviceTags` with `organism: { tailscale: { tags: ["tag:shop"] } }` on its props. Its App's Commit carries them, and `GET /apps/{name}` and `organismctl app show` report them under the Worker. Changing them redefines the service in place, without restarting the App's Node. Each must be a `tag:name`, which `alchemy plan` and organismd both check; an Organism without Tailscale refuses them, as does a Worker with `workersDev: false`. Every tag a Worker uses must be owned by the node's tag in the policy, with approval and grant rules of its own like `tag:organism-svc`'s below; a tag the client can't apply fails the service's definition, not the deploy. A Worker's own tags don't isolate it from the App's other Workers: Serve forwards the client's `Host` unchanged and names no Service, so the App's router can't tell which service a request arrived on, and a tailnet client that can reach any of an App's services can reach every Worker of the App. Put Workers that need separate trust in separate Apps, by not joining them with service bindings ([ADR 0019](docs/adr/0019-app-workers-share-one-trust-boundary.md)).

Workers joined by service bindings deploy as one App, sharing its Node, so its services all proxy to that one Node and are kept, drained and deleted under the same rules. Since celld serves one script of an App over HTTP, an App with more than one Worker gets a router, generated by the Alchemy provider and deployed last under the reserved script name `organism-router`: it sends a request whose Host starts with a Worker's script name to that Worker (if it has a service), and every other request to the anchor Worker, whose script is the App's name and which keeps its Durable Objects. Without Tailscale the names only route, behind your own ingress, which must keep the client's Host. A script name with a service is unique across the Organism's App names and services, so organismd refuses (409) a Commit taking one another App already holds; no Worker of a routed App may be named `organism-router`. celld fires only the router's crons, so the router declares every Worker's and, on each, runs the `scheduled` handler of every Worker declaring that cron through a reserved named entrypoint, `__OrganismScheduled`, which no Worker may export or bind itself. `organismctl status` prints a row for each service, and `organismctl app show` a block for each Worker. A service a Commit drops is deleted at the next pass, but only while organismd keeps running; one dropped across a restart stays defined until you delete it in the admin console.

Set `apiService` to also serve the Organism API over the tailnet as the API Service, `svc:<apiService>`, at `https://<apiService>.<tailnet>.ts.net`. It has no default, and organismd refuses to start when it is set without `api.listen`, since the service proxies HTTPS 443 to that TCP API. Every request through it still needs an API token, so point Alchemy's `ORGANISM_URL` at the service URL and keep the token. organismd defines and advertises it the way it does an App's service, but serves it by proxying to `api.listen`, not to a Node. It carries the `apiServiceTags`, which are required with `apiService` and never fall back to the `serviceTags`, so the tailnet's grants to the API stay separate from its grants to the Apps, and a comment naming the Organism's API, which marks it as organismd's; a service of that name organismd didn't define is a `conflict` and left alone. No App may take its name: creating one answers 409. `GET /status` reports it under `tailscale.apiService` (name, URL, state and error, the same states as an App's service), and `organismctl status` prints an `API Service:` line. organismd never deletes its definition; after unsetting `apiService`, delete `svc:<apiService>` in the admin console if you no longer want it.

### Gate a Worker's tailnet ingress

Set a stock `Cloudflare.Worker`'s `access: { policies: [...] }` to narrow who can reach that Worker over the tailnet. For example, `access: { policies: [{ decision: "allow", include: [{ email: { email: "sam@example.com" } }] }] }` allows that Serve login if tailnet grants already permit reaching the App. Local `Cloudflare.Access.Policy` and `Cloudflare.Access.Group` declarations can share rules. This is not Cloudflare Access or an Organism API token; it does not issue JWTs or admit public traffic. The App is still the trust boundary, and internal bindings are not gated. See [ADR 0022](docs/adr/0022-worker-access-policies.md) for the supported policy and capability forms.

Gated Apps require Landlock and loopback ingress. Landlock confines Nodes, not other host processes. Any process on the host that can reach a Node's port can forge `Tailscale-User-*` headers. Trust the host and fence Node ports from other local users with host firewall rules; do not expose them through an unsanitized proxy.

With celld 0.6.3, keep WebSockets in Durable Objects for gated Workers and for all members of multi-Worker Apps. The App Router forwards through service bindings, which drop Worker-owned upgrades.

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

`organismctl status` lists each App's service, state and URL (with its error, if any), `organismctl app show APP_NAME` adds them to the App's settings, and `GET /apps/{name}` reports them under `tailscale`. In a stack, `app.url` is the service's `https://<app>.<tailnet>.ts.net` URL, `app.port` is the Node's public port the service proxies to, and the App's `tailscale` attribute holds the service's name, URL and state as organismd reported them at the end of the deploy. On an Organism without Tailscale, `app.url` is `http://127.0.0.1:<port>`, for an external ingress to front, and there is no `tailscale` attribute. `app.port` and `app.url` are as of the last deploy: a Roll, or a restart that finds the Node's port taken, moves the Node to a new port without one, so read the current port from `GET /apps/{name}` (`port`) or `organismctl app show APP_NAME`. A Replacement is a new App, so it gets a new service URL.

| State              | Meaning                                                                                                                         | What to do                                                                                         |
| ------------------ | ------------------------------------------------------------------------------------------------------------------------------- | -------------------------------------------------------------------------------------------------- |
| `defining`         | organismd hasn't defined the service yet                                                                                        | wait; it settles within a pass                                                                     |
| `awaitingApproval` | defined, served and advertised, but the tailnet hasn't approved the node as its host                                            | check the `autoApprovers.services` rule for the service's tags, or approve it in the admin console |
| `serving`          | approved; reachable from devices the grants allow                                                                               | nothing                                                                                            |
| `conflict`         | a service of that name exists that organismd didn't define (its comment isn't organismd's marker), so organismd leaves it alone | delete that service in the admin console, or pin the App's `name` to another                       |
| `error`            | the definition or `tailscaled` failed; the error says why, and organismd retries                                                | fix the cause, often a tag the client can't apply (step 1)                                         |

None of these fails a deploy: `alchemy deploy` waits up to 30 seconds for a new service to be approved, then succeeds and prints a warning naming the App, the service and its state when it is still `awaitingApproval`, or is `conflict` or `error`. Apps behind a service receive Serve's `Tailscale-User-Login`, `Tailscale-User-Name` and `Tailscale-User-Profile-Pic` headers along with `X-Forwarded-For`, `-Host` and `-Proto`.

**Without Tailscale, an App is reachable only on its Node's loopback port.** If Tailscale is later removed from the config, organismd still restores the App, but only an external ingress pointed at `127.0.0.1:<port>` reaches it, and that ingress must follow the port after each Roll.

**Losing the node's state (the data directory, or `<dataDir>/tailscale`) makes the next start join as a new device.** The old device is tagged and not ephemeral, so it stays in the tailnet, offline, and the new one's hostname gains a `-N` suffix. organismd can't delete it (the client has no `devices:core` scope); remove the stale device in the Tailscale admin console, then rename the new one if you want the plain hostname back. The services keep their definitions and addresses, and the new node hosts them once approved.

## Serve Apps publicly

A Worker can opt into public hostnames. organismd runs [`cloudflared`](https://developers.cloudflare.com/cloudflare-one/connections/connect-networks/) and [Pingap](https://github.com/vicanso/pingap) itself, only while it holds the Bucket lease: the tunnel carries each request from Cloudflare's edge to Pingap on a loopback port, and Pingap routes it by `Host` straight to the App's Node. Add a `public` section to the config:

```jsonc
"public": {
  "domains": ["apps.example.com"],                 // each App's hostname is one label under one of these
  "tunnelTokenFile": "/run/credentials/organismd/tunnel-token", // the tunnel's token, mode 0600
  "pingap": { "listen": "127.0.0.1:8090" },        // loopback, outside celld.portRange
}
```

Set up once, outside organismd:

1. **Binaries.** Put `pingap` 0.15 or newer and `cloudflared` 2025.4.0 or newer (the first with `--token-file`) on organismd's `PATH`. organismd refuses to start without them.
2. **Tunnel.** Create a remotely-managed Cloudflare Tunnel. In its public hostname (ingress) settings, send `*.<domain>` to `http://<pingap.listen>` for each domain, followed by a final catch-all answering `http_status:404`.
3. **DNS.** Add a proxied wildcard record, `*.<domain>` as a CNAME to `<tunnel id>.cfargotunnel.com`, for each domain.
4. **Token.** Write the tunnel's token to a file owned by organismd's user with mode 0600, and name it in `tunnelTokenFile`; organismd refuses a token file anyone else can read. Never put the token in the config or the environment. Under systemd, `LoadCredential=` can supply it, as it can the secrets identity (`organism-secrets-identity`).

In a stack, a Worker's stock `domain` prop gives it public hostnames, as it does on Cloudflare: `domain: "shop.apps.example.com"`, or `domain: { name: "shop.apps.example.com", aliases: ["www.apps.example.com"] }` for more than one. Each must be exactly one label under one of the `domains`, so the wildcard record and certificate cover it (list a deeper domain to allow deeper names); `redirects` and zone props are refused. The Worker's `url` is then `https://<domain name>`, and its `urls` and `domain` attributes list them all. The App's Commit carries each Worker's hostnames, and organismd refuses them on an Organism without a `public` section, outside the domains, or when another App holds one. Changing them rewrites the App's routes without restarting its Node. `GET /apps/{name}` and `organismctl app show` report each Worker's hostnames and URLs, and `organismctl status` prints a `Public:` line with Pingap's and `cloudflared`'s state.

A Roll waits until Pingap proxies to the new Node before the old one hands off, and deleting an App stops its Node while its route stays, so the requests it accepted reach their clients, then removes the route. Pingap overwrites `X-Forwarded-For` with Cloudflare's `Cf-Connecting-Ip` and sets `X-Forwarded-Proto: https`, sets the Tailscale identity headers (`Tailscale-User-Login`, `-User-Name`, `-User-Profile-Pic`, `Tailscale-App-Capabilities`, `Tailscale-Headers-Info`, `Tailscale-Funnel-Request`) to empty values so no public client can forge one, and passes every other client header through. A Worker should treat an empty `Tailscale-User-Login` as no caller. organismd applies no rate limits; configure them at Cloudflare's edge.

## Manage an existing App

Use the App's name from `organismctl status`:

```sh
organismctl app show APP_NAME          # settings, Node, ownership, and cleanup state
organismctl app show APP_NAME --json   # full API response, including Node environment values
organismctl app config APP_NAME        # committed configuration, Version, and Artifact as JSON
organismctl app update APP_NAME --memory-mb 512 --placement-weight 2
```

Updates leave unspecified fields unchanged. Limits apply to the App's Node; `--memory-mb auto` and `--placement-weight auto` clear explicit limits and restore automatic budget sharing. The Node environment is a whole-field replacement: repeat `--env KEY=VALUE` for every variable to keep. These are Node process variables, not Worker vars. `--clear-env` removes all App-specific Node environment variables. `show` and `update` print a summary by default (environment keys only), or the API response with `--json`. `config` prints pretty JSON by default, or compact JSON with `--json`. For an App of several Workers, `config` shows only the Worker deployed last (its router, when it has one); `app show --json` lists every Worker of its last Commit under `workers` (`role`, `script`, `artifact`), and `GET /apps/{name}/workers` adds each Worker's committed config.

A change to an App's memory, placement weight, or Node environment **Rolls** it without stopping it: a Node of the next generation starts beside the old one, with its own data directory and port and the App's full memory share, so the host briefly runs over its memory budget. Once the new Node passes celld's health check and serves the App's Deployment, the change is recorded with the new Node's generation and port in one Registry write, the Tailscale Service moves to the new port, and the old Node hands its cells to the new one and its data directory is deleted. Requests keep reaching the old Node until then; one that arrives just as Serve switches over can get a 503, and an external ingress must follow the App's new `port`. A new Node that doesn't serve within `rollTimeoutSeconds` (default 120) is stopped, the change is not applied, and the old Node keeps serving its configuration, also across a crash or daemon restart. The update then fails, saying so, and status reports the failed Roll under the App's `roll` (`state: "failed"`) until a later change Rolls the App or returns it to the configuration its Node runs. While a Roll runs, status lists both Nodes and reports `roll` with `state: "rolling"` and `overcommitMb`, the memory the two Nodes hold over the budget.

**A Roll or restart re-restores every cell of the App on the new Node, and a large D1 pays for it.** celld restores a cell whose chain is at least `CELLD_LTX_PAGED_MIN_MB` (default 256) by paging: the Node serves from an empty sparse file, reads each page from the bucket on first use, and fills the file in the background at `CELLD_LTX_HYDRATE_MBPS` (default 16). A paged file is never kept across a shutdown, so every Roll, restart, or celld bump starts the fill again from zero. On celld 0.6.x the background fill recounts the whole cut, under the same lock foreground reads take, after every run it faults in: a 9 GB D1 took 111 minutes at one core, and D1 reads stalled for seconds the whole time (2026-10-13; `.scratch/hydration-mitigation-plan.md` while it exists). Never restart a Node to clear D1 stalls during a fill; it restarts the fill. Until celld's recount is fixed, set `CELLD_LTX_HYDRATE_MBPS=0` in the App's Node environment (`organism: { nodeEnv }`) to keep such a cell sparse: no fill, no recount, cold pages read from the bucket on first use. That paged activation never qualifies for epoch GC (below): its cell keeps every epoch prefix while the activation lives, so with hydration off each Roll or restart adds an epoch prefix that nothing deletes until a later activation of the cell hydrates to completion or restores by download. The recommended rate is set by Spec #8 (Organism) in PRO-617, which turns the fill back on at `CELLD_LTX_HYDRATE_MBPS=4`; follow that ticket's outcome rather than this paragraph's `0` once it lands. Do not disable paging (`CELLD_LTX_PAGED=0`, or a `CELLD_LTX_PAGED_MIN_MB` above the chain) for a cell larger than the App's memory: a non-paged restore clones the chain in memory, and the Node sheds the cell at its `memoryMb` ceiling instead of finishing.

```sh
organismctl app update APP_NAME --env RUST_LOG=warn
organismctl app update APP_NAME --memory-mb auto --placement-weight auto --clear-env
organismctl app rotate-storage-credentials APP_NAME  # new storage key, Rolled onto, old one revoked
organismctl app delete APP_NAME        # type the exact App name to confirm
organismctl app delete APP_NAME --yes  # explicit confirmation for automation
```

**By default an App's bucket use grows with every activation of its cells.** Each activation, such as the restores a Roll or a restart causes, can add a new epoch prefix, and celld keeps every older one. Set `celld.ltxRetentionSeconds` in the daemon config to turn on celld's epoch GC for every Node: a cell's owner then deletes the epoch prefixes no restore reads, keeping its own epoch, the one before it, and any younger than that many seconds. An App's own `CELLD_LTX_RETENTION_SECS` in its Node environment overrides it, and `0` there turns epoch GC off for that App. Leave it unset (the default) for no deletion. Epoch GC needs list-after-write consistency from the bucket, and a deleted epoch can't be recovered. It needs celld 0.6.1 or newer, so unset it before you pin an older celld. Preview what it would delete with `organismctl celld APP_NAME -- cell gc --dry-run --grace-secs 3600`: for each cell it prints the epoch prefixes epoch GC can delete, their bytes, and the restore base, and it writes nothing. The real deletion runs only on a Node with a positive `CELLD_LTX_RETENTION_SECS`, using that grace, and a cell deletes only while it is active, after its activation has a write and, if paged, after its local file is complete; one pass deletes at most 64 epochs of a cell.

**Idle cells stay in memory, and a Node takes request bodies up to 1 GiB, unless you set limits.** Three daemon config keys in `celld` set celld's limits on every Node whose App's own Node environment doesn't: `celld.idleEvictSeconds` (`CELLD_IDLE_EVICT_S`) evicts a cell idle for that many seconds, so it hibernates and frees its memory; `celld.maxResidentCells` (`CELLD_MAX_RESIDENT_CELLS`) caps the cells a Node holds in memory at once, enforced at admission; `celld.maxRequestBodyBytes` (`CELLD_MAX_REQUEST_BODY_BYTES`) caps a public Worker request's or a direct Durable Object request's body, at most `1073741824` (1 GiB, celld's default), and celld answers 413 past it. Each must be greater than 0. Leave a key unset (the default) to set nothing and keep celld's behaviour: without idle eviction only memory pressure or the cap removes an idle cell, and without a cap residency is unbounded. Each applies per Node, so per App, not per host, and takes effect at each Node's next start; an App's own value in its Node environment overrides it. As a starting point, set `idleEvictSeconds` to `600`, which keeps a quiet App's memory near its working set at the cost of a cold start for a cell idle for ten minutes, and pair it with `ltxRetentionSeconds`, since each reactivation can add an epoch; set `maxRequestBodyBytes` to what your Apps actually accept, such as `104857600` (100 MiB), so a tailnet client or your own ingress can't send a Node a 1 GiB body; and leave `maxResidentCells` unset unless every App's memory share is known: celld's sizing is about 1,000 resident cells per 8 GB, and a cap of `memoryMb / 8` for the smallest App's share keeps every Node within it.

**A D1 backup, like any backup of an App's data, is a copy of the App's whole Prefix.** celld has no backup or export command, no D1 dump (`dump()` throws) and no Time Travel, so back up an App's KV, D1, Queue, R2 and Durable Object data by copying every object under its Prefix, never one cell's objects alone, and restore the Prefix whole. The Prefix doesn't hold the App's Registry record, sealed secrets or Artifacts, which live under `_organism/`. Never put a lifecycle or expiry rule on an App's Prefix, beyond aborting incomplete multipart uploads: celld never deletes a cell's `cells/<cell>/own.json` and refuses to acquire a cell whose record was lost, and recovering it is a manual procedure (celld's `docs/guarantees.md`, "The ownership record").

**Deleting an App permanently removes its entire Prefix and persistent data, not just its running Nodes. There is no keep-data mode.** Without `--yes`, deletion requires terminal input and an exact-name confirmation. The command displays the managing Stack/stage when known and reports success only after the API confirms cleanup is complete. A failed or timed-out DELETE can still have started irreversible deletion: organismctl checks the App once, reports pending cleanup and retry timing when available, and exits unsuccessfully without sending another DELETE. Check `app show` or `status` for subsequent progress.

All App commands accept `--socket PATH` (or `ORGANISM_SOCKET`) and `--timeout-seconds N` before or after the App subcommand. Each API request has a 60-second deadline by default; confirmation time is excluded, and a deletion failure's follow-up state check is capped at five seconds. Increase the deadline for a slow Roll or large Prefix cleanup: a Roll can take up to `celld.rollTimeoutSeconds` (120 s by default), and organismd finishes it even if `app update` gives up waiting, so check `organismctl app show` for its `roll`.

Operator updates and deletion do not edit Alchemy state. For an App managed by Alchemy, change or destroy its Stack for lasting desired-state changes.

## Deploy an App

### Provider distribution

`@wyattjoh/organism-alchemy` publishes TypeScript source for Bun consumers, including `src/runtime.ts`, which the Worker builder resolves relative to its own module. The package pins its Alchemy and Effect dependencies; consumers must keep their Effect overrides aligned. Configure the `@wyattjoh` scope to use `https://git.trex-neon.ts.net/api/packages/wyattjoh/npm/` and supply a package-read credential for private installs. Do not commit registry credentials.

Pushes to `main` run [Release Alchemy](.forgejo/workflows/release.yml) using the Forgejo-aware fork of release-please, pinned to a full commit in `wyattjoh/release-please` (not the GitHub-only upstream Action or the public npm package). Releasable Conventional Commits affecting `packages/alchemy` open or update a version/changelog PR. Merge that PR to create an `organism-alchemy-v<version>` release and publish its exact tagged source after formatting, lint, typecheck, unit tests, and a pack dry run. Only Alchemy is released; the private workspace and console are excluded. Breaking changes stay below 1.0 until deliberately promoted. The bootstrap SHA excludes history before this branch's package-distribution work.

Configure these repository Actions secrets before enabling releases:

- `RELEASE_PLEASE_TOKEN`: a Forgejo token able to read the private `wyattjoh/release-please` fork and read/write this repository's branches, tags, releases, PRs, issues, labels, and comments. The fork's exact least-privilege scope matrix is not independently verified; verify access with the bot identity and branch protection settings.
- `NPM_TOKEN`: a Forgejo credential with package read/write access for owner `wyattjoh`. The workflow creates an ephemeral `packages/.npmrc` (Bun reads the workspace root's, not the package's) referencing this environment variable and removes it on exit; no token is committed.
- `DEVENV_AGENTS_TOKEN`: the existing optional CI credential for the private devenv input, if required by your runner.

`publishConfig.registry` targets Forgejo rather than public npm. Already-published versions are skipped; registry authentication, transport, and server errors fail the job rather than being treated as a missing version. If publication fails after a release is created, rerun the workflow (or use `workflow_dispatch` on `main`) before merging another release PR. The publish job checks out the release tag's source but runs the publication scripts from the workflow's own commit, so a fix to them on `main` applies to an existing release. Never overwrite a published version. Publishing and a clean authenticated install must succeed before a consumer switches from its local provider link to the registry version.

A stack written for Cloudflare deploys to an Organism by swapping `Cloudflare.providers()` and `Cloudflare.state()` for `Organism.providers()` and `Organism.state()`, which keeps the stack's state in the Organism's bucket. Nothing else changes: the stack yields stock `Cloudflare.Worker` and `Cloudflare.Website.*` resources and returns their `url`. Each Worker is the deploy unit, as on Cloudflare: Workers joined by service bindings deploy together as one App, sharing its Node, Prefix and data, named after its anchor Worker (the one no other Worker binds), and Committed atomically. This example assumes `alchemy.run.ts` and `worker.ts` are in `packages/alchemy/`, where the local provider and Alchemy dependencies are available (change the import path if you integrate the package into another project):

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

For the console, configure the profile from `packages/console`, then run `bun run deploy --profile strix --stage dev --yes`. Its Worker receives the selected URL as a plain binding and the token as a Brokered secret, not in its Artifact. Set `ORGANISM_RUNTIME_URL` when Nodes need a different API address (for example `http://127.0.0.1:3004` on Strix); it changes only the Worker's binding, not the deployment profile's URL. Without it, the profile URL must be reachable from **both** the deploy machine and the Organism's Nodes. Profiles do not open SSH tunnels or retrieve remote credential files; exposing the API safely (for example on a private network) remains the operator's responsibility.

A Worker's `url` is its public hostname when it has a `domain` (see [Serve Apps publicly](#serve-apps-publicly)), else its Tailscale Service URL, else, for the App's anchor Worker only, `http://127.0.0.1:<port>`, its Node's loopback port, as of the last deploy; a request there with a Host naming no Worker reaches the anchor, so the App's other Workers have no loopback `url`. Without Tailscale, put your own ingress in front of that port for other clients, and have it follow the port after each Roll (`GET /apps/{name}` reports the current one). `workersDev: false` keeps a Worker private, reachable only through service bindings, except that a routed App's anchor still serves the Hosts naming no Worker, and any of the App's services reaches it (ADR 0019). `Cloudflare.Worker.URL` (in `env`, or `VITE_PUBLIC_URL: Cloudflare.Worker.URL` for a Vite site) resolves before the build to the URL the Worker will be served at; it is refused for a Worker with no URL of its own. The optional `organism` key on a Worker's props sets App-wide settings (`memoryMb`, `placementWeight`, `nodeEnv`, the Node's process environment), which any Worker of the App may set but two may not set differently, and the Worker's own `tailscale.tags`. `Organism.attributesOf(worker)` reads a deployed Worker's App, anchor flag, Version, port, service and public hostnames.

`Cloudflare.Website.Vite` (TanStack Start, React Router and Vite SPAs), `Cloudflare.Website.Foldkit`, `Cloudflare.Website.EffectUI`, `Cloudflare.Website.Astro` and `Cloudflare.Website.StaticSite` deploy too, built by Alchemy's own source providers and collapsed into the one module celld runs; a site with no server output deploys as celld's asset-only project. Astro needs `@alchemy.run/frontend-frameworks` (the same version as `alchemy`) and `astro` 7, and its build sees only plain vars. Redacted values are never made available at build time, even with a public prefix. Other Website kinds are refused at plan time, naming the kind.

A deployed Worker never moves to another App, whose Prefix doesn't hold its data: a plan whose bindings would join two deployed Apps, or split one, is refused, naming the Workers and the binding. Removing a Worker from the stack detaches it from its App at the App's next Commit, and destroying the App's last Worker deletes the App. Destroy the stack with `bun ../node_modules/alchemy/bin/cli.js destroy --stage dev --yes`; destroying an App removes its Prefix and its data. The provider is not a Cloudflare API emulator: unsupported celld bindings and features are refused, often at plan time. See [the provider package](packages/alchemy) and [ADR 0013](docs/adr/0013-worker-is-the-deploy-unit.md) for the integration boundary.

### Migrating from `Organism.App`

`@wyattjoh/organism-alchemy` 0.5 removes `Organism.App`. Upgrade organismd first: it refuses the old App fields and Commit shape, but keeps serving every App created the old way, with its old Tailscale Services and public hostname, until that App's first new Commit. Then move each stack over, keeping its App's Prefix, data and Durable Objects:

1. Delete the `Organism.App` declaration, and return the Worker's own `url` (or read `Organism.attributesOf(worker)`) instead of the App's attributes.
2. Pin the old Primary Worker's `name` to the old App's name (`organismctl status` lists it), so it becomes the anchor of an App of that name. Leave its other Workers' names as they were; their script names were already their `workerName`s.
3. Move the App's props onto the Worker:

   | `Organism.App` prop | On the Worker |
   | --- | --- |
   | `name` | the anchor Worker's `name` |
   | `memoryMb`, `placementWeight` | `organism: { memoryMb, placementWeight }` |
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
- celld refuses a request path ending in `/` other than `/`, so an asset-only Worker's nested `dir/index.html` page answers 404 (`/dir/`, and `/dir` and `/dir/index.html`, which redirect there). A static Astro site (`output: "static"`) deploys asset-only, so its nested pages are affected.
- A Worker that doesn't Commit its App (a callee, or a root a deploy leaves unchanged) records the App's Version and port as of before that deploy's Commit; its `url` is current.
- Ordinary changes to a deployed Worker's pinned `name` are now refused in both planning and reconcile to avoid stranding Durable Object data. Only the proven legacy-primary alias correction described above is allowed.

## Console

`packages/console` is a public, read-only console. Its `ConsoleLive` Durable Object consumes organismd's authenticated `GET /events` NDJSON stream and broadcasts redacted status and committed App configs over `/api/live` WebSockets. All viewers share one upstream connection; configs are fetched only when an App's committed Workers change. Browser reconnects receive complete snapshots and retain the last data with a reconnecting indicator.

App changes trigger snapshots immediately. Stock celld exposes diagnostics only through `/state`, so organismd samples those every five seconds while the feed has subscribers. No browser or Durable Object polls `/status`. The event endpoint is private, like the rest of the daemon API; only the console's existing public schemas cross into the browser.

Upgrade organismd before deploying this console: it requires `/events`. Then, from `packages/console`, set `ORGANISM_URL` and `ORGANISM_API_TOKEN` (an observer token, `organismctl token create --name console --observer`) and run `bun run deploy`; the console answers on its App's service URL, or its Node's loopback port without Tailscale. The profile or `ORGANISM_URL` selects the deploy-machine endpoint; `ORGANISM_RUNTIME_URL`, when set, selects the Node-reachable endpoint. The API token remains a Brokered secret. Deployment runs through Varlock using `packages/console/.env.schema`. Keep values or 1Password references and plugin initialization in a gitignored `.env.local`; leave the URL/token pair unset to use an Alchemy profile. Alchemy builds the bound Website during deployment.

For fixture-only development, run `bun run dev`; Vite serves the same WebSocket protocol without a daemon. Open `/?app=sample` to explore the App map above a focused Worker graph. Select a Worker in the map or follow neighbouring Worker links; `?worker=<script>` preserves focus in the URL, and an absent or removed script defaults to the anchor. Single-Worker Apps show their inputs and bindings without a map. Run console checks with `bun run lint`, `bun run typecheck`, and `bun run test`.

## Agent skills

- [`skills/setup-organism`](skills/setup-organism/SKILL.md) provides `/setup-organism` (Codex: `$setup-organism`), an opt-in setup workflow that inventories an Alchemy project's Cloudflare dependencies, proposes compatible provider swaps, and configures the approved target without deploying or migrating data.
- [`skills/organismd`](skills/organismd/SKILL.md) guides agents through deploying an App, including local provider integration, plan approval, verifying the App at its URL, and safe recovery. Its bundled references cover daemon prerequisites and optional features.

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

Run `devenv test` to start SeaweedFS and run Rust formatting, Clippy, Oxfmt, Oxlint, type checking, and all tests, including real Alchemy stack tests. Lefthook checks staged Rust and Alchemy files before commits. The daemon and its tests also build and run on macOS, where the daemon needs `sandbox.mode` `none` and the tests pick it on their own, with two further differences: celld Nodes don't die with an organismd that is killed or crashes (macOS has no parent-death signal, so look for leftover `celld` processes after an interrupted run), and the container tests skip when `docker info` reaches no engine; container serving against Docker Desktop is untested. `git commit --no-verify` bypasses hooks in an emergency, and `lefthook uninstall` removes the installed shims without removing the configuration. Alternatively, run `devenv up` in one terminal and `cargo test` inside `devenv shell` in another. SeaweedFS is the local integration-test service and is not a celld-qualified storage backend; MinIO remains available as an unqualified production backend. Read [AGENTS.md](AGENTS.md) and the relevant [path-scoped rules](.claude/rules/) before changing code.

## Dependency updates

Renovate runs as the `renovate` bot from `.forgejo/workflows/renovate.yml`, weekly on Mondays at 06:00 UTC and on manual dispatch; its policy is `renovate.json5`. Updates are review-only, with no automerge and no lockfile maintenance.

Checking a box in the bot's open Dependency Dashboard, or in an open bot PR that targets `main`, starts a run only when `wyattjoh` checks it; bot edits never retrigger the job. The job uses the inherited user secrets `RENOVATE_TOKEN` (the bot's PAT) and `RENOVATE_GITHUB_COM_TOKEN` (public GitHub lookups), and the bot needs write access to the repository.
