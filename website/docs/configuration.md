# Configuration

The daemon reads one JSONC file, by default `$XDG_CONFIG_HOME/organism/config.jsonc` or `~/.config/organism/config.jsonc`. Pass another path with `--config` or `ORGANISM_CONFIG`.

The file describes the host. App settings arrive with each [deploy](/docs/deploys). Restart the daemon to apply a change, which also restarts every app. An unknown key stops the daemon from starting.

## A minimal file

`bucket` and `budget.memoryMb` are always required. A new Organism must also set `storageCredentials`.

```jsonc
{
  "bucket": "my-organism-bucket",
  "region": "us-east-1",
  "budget": { "memoryMb": 4096 },
  "api": { "listen": "127.0.0.1:8081" },
  "secrets": { "identityFile": "/etc/organism/identity" },
  "storageCredentials": { "mode": "prefix", "backend": "aws" },
}
```

## Storage and state

| Key | Default | Meaning |
| --- | --- | --- |
| `bucket` | required | Bucket name, without a path. |
| `endpoint` | AWS S3 | URL of an S3-compatible server. |
| `region` | `"us-east-1"` | The bucket's region. |
| `dataDir` | `$XDG_STATE_HOME/organism`, or `~/.local/state/organism` | Local working files and the Tailscale node's identity. |
| `lease.ttlSeconds` | `30` | How long a crashed daemon keeps the [bucket lease](/docs/state-and-recovery). At least 3; from 36 on, an idle app costs no storage requests but the hourly measure of its size. |

Do not change the spelling of `endpoint`, `region` or `bucket` later. Together they identify the Organism to its Tailscale services and storage keys, even over the same data.

## API

| Key | Default | Meaning |
| --- | --- | --- |
| `api.socket` | `$XDG_RUNTIME_DIR/organism/organismd.sock`, else `<default data dir>/run/organismd.sock` | The Unix socket for `organismctl`. Its directory must be owned by the daemon's user with mode `0700`. |
| `api.listen` | unset | IP address and port for deploys. Unset means no TCP API. |

Access to the socket is administrator access. The TCP listener needs a [token](/docs/api-tokens) but speaks plain HTTP, so keep it on loopback and publish it through [Tailscale](/docs/tailscale) or a TLS proxy.

## Secrets

`secrets.identityFile` is the path of a file that holds one age identity, owned by the daemon's user, with no access for group or others (mode `600`). With `"secrets": {}` the daemon reads the systemd credential `organism-secrets-identity` instead, which root or the daemon's user must own and others must not be able to reach. The daemon refuses to start on a file that [breaks its rule](/docs/secrets#the-secrets-identity). Without the section, apps cannot have [secrets](/docs/secrets).

## Storage credentials

| Key | Default | Meaning |
| --- | --- | --- |
| `storageCredentials.mode` | none | `"shared"`, `"prefix"` or `"bucketPerApp"`. See [install](/docs/install). |
| `storageCredentials.backend` | none | `"r2"` for `bucketPerApp`; `"aws"`, `"seaweedfs"` or `"minio"` for `prefix`. |
| `storageCredentials.adminAccessKeyId` | the daemon's own key | The identity that issues keys. Not for `r2`. |
| `storageCredentials.adminSecretKeyFile` | none | File with that identity's secret. Set both or neither. |
| `storageCredentials.accountId` | none | Cloudflare account. Required by `r2`, refused elsewhere. |
| `storageCredentials.apiTokenFile` | none | File with a Cloudflare API token. Required by `r2`, refused elsewhere. |
<!-- agents -->
| `storageCredentials.apiUrl` | Cloudflare's API | For testing only. |
<!-- /agents -->

Both files must be owned by the daemon's user and readable by no one else. `prefix` and `bucketPerApp` need the `secrets` section, and `minio` and `seaweedfs` need `endpoint`. MinIO is not recommended: on Linux, workerd can fail to join its cluster or renew its lease on it.

Without this section, an Organism that already has apps runs as `shared` and logs a warning.

## Resources

| Key | Default | Meaning |
| --- | --- | --- |
| `budget.memoryMb` | required | [Memory](/docs/resources) shared out among apps. |
| `limits.mode` | `"cgroup"` | `"none"` turns memory limits off. |
| `limits.maxRequestBodyBytes` | `1073741824` | Largest request body an app accepts. 1 GiB is also the maximum. |
| `portRange.first`, `portRange.last` | `20000`, `29999` | [Loopback ports](/docs/resources) for apps. Set both together. |
| `rollTimeoutSeconds` | `120` | How long a new version may take to become ready, and how long one `organismctl d1` request may run. |
| `unreadyRestartSeconds` | `30` | How long a serving app may fail every health check before it is [killed and restarted](/docs/resources#cpu). A blocked app is ended after about 60 seconds whatever the value. |
| `d1.migrationTimeoutSeconds` | `120` | Time limit for [D1](/docs/d1) migrations in a deploy. |
<!-- agents -->
| `operator.maxBodyBytes` | `104857600` | Largest body for the D1, KV and R2 management commands. |
<!-- /agents -->

## Sandbox

| Key | Default | Meaning |
| --- | --- | --- |
| `sandbox.mode` | `"landlock"` | `"none"` turns the [sandbox](/docs/security) off. |
| `sandbox.readPaths` | `[]` | Extra host paths every app may read. |
| `sandbox.apiApps` | `[]` | Names of apps that may connect to `api.listen`. |

The daemon refuses a `readPaths` entry that would expose its data directory or its secrets.

## Tailscale

An empty section, `{}`, turns [Tailscale](/docs/tailscale) on with the defaults. Without the section, Organism joins no tailnet.

| Key | Default | Meaning |
| --- | --- | --- |
| `tailscale.hostname` | `"organism"` | The node's name when it first joins. |
| `tailscale.tags` | `["tag:organism"]` | The node's tags when it first joins. |
| `tailscale.serviceTags` | `["tag:organism-svc"]` | Tags for each worker's service. |
| `tailscale.apiService` | unset | Publishes the API as a service of this name. Needs `api.listen`. |
| `tailscale.apiServiceTags` | none | Tags for the API's service. Required with `apiService`. |
| `tailscale.port` | `0`, a random one | UDP port for direct connections. |
| `tailscale.appMachines` | `false` | Gives each app a [machine of its own](/docs/tailscale#app-machines), leads each worker's address to that worker alone, and keeps workers from calling the tailnet. An existing app takes this up at its next deploy that changes something, with a short outage. |
| `tailscale.appTags` | `["tag:organism-app"]` | Tags for each app's machine, unless the app [sets its own](/docs/tailscale#app-machines). |
<!-- agents -->
| `tailscale.apiUrl` | `"https://api.tailscale.com"` | For testing only. |
<!-- /agents -->

## Public hostnames

Without this section no app may have a [public hostname](/docs/public-hostnames).

| Key | Default | Meaning |
| --- | --- | --- |
| `public.domains` | required | List of domains. Each hostname is one label under one of these. |
| `public.tunnelTokenFile` | required | File with the Cloudflare Tunnel's token. |
| `public.pingap.listen` | required | Loopback address and port of the local proxy, outside `portRange`. |

## Environment variables

Credentials come from the daemon's environment, never from the file. They are not passed on to apps.

| Variable | Use |
| --- | --- |
| `AWS_ACCESS_KEY_ID`, `AWS_SECRET_ACCESS_KEY` | Bucket credentials. Required. |
| `AWS_SESSION_TOKEN` | Optional session token. |
| `ORGANISM_TAILSCALE_CLIENT_SECRET` | Required with a `tailscale` section. |
| `ORGANISM_API_TOKEN` | Optional emergency administrator token for the TCP API. |
| `ORGANISM_CONFIG` | Path of the config file. |

<!-- agents -->
## Keys that were removed

The daemon refuses to start if it finds a `containers` section, `secrets.listen` or `budget.placementWeight`. Delete them.
<!-- /agents -->
