# Configuration

The daemon reads one JSONC file: JSON with comments and trailing commas. By default it is `$XDG_CONFIG_HOME/organism/config.jsonc`, or `~/.config/organism/config.jsonc`. Pass another path with `--config` or `ORGANISM_CONFIG`.

This file describes the host. Nothing about an individual app belongs in it; app settings arrive with each [deploy](/docs/deploys). The daemon reads it once at startup, so restart the daemon to apply a change. That restarts every app.

An unknown key is an error, not a warning, and the message names the key.

## A minimal file

Two keys are always required, `bucket` and `budget.memoryMb`. A new Organism must also choose `storageCredentials`.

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

| Key | Type | Default | Meaning |
| --- | --- | --- | --- |
| `bucket` | string | required | Bucket name, without a path. |
| `endpoint` | URL | AWS S3 | An S3-compatible server, such as `https://s3.example.com`. |
| `region` | string | `"us-east-1"` | The bucket's region. |
| `dataDir` | path | `$XDG_STATE_HOME/organism`, or `~/.local/state/organism` | Local working files: app data directories, the Tailscale node's identity, proxy config. |
| `lease.ttlSeconds` | integer, 3 or more | `30` | How long a crashed daemon keeps the bucket. The daemon renews the lease every third of this. |

The Organism's identity is derived from `endpoint`, `region` and `bucket` together. Changing the spelling of any of them makes it a different Organism to its Tailscale services and storage keys, even over the same data.

## API

| Key | Type | Default | Meaning |
| --- | --- | --- | --- |
| `api.socket` | path | `$XDG_RUNTIME_DIR/organism/organismd.sock`, else `<default data dir>/run/organismd.sock` | The Unix socket `organismctl` uses. Its directory must be owned by the daemon's user with mode `0700`. |
| `api.listen` | IP address and port | unset | A TCP listener for deploys. Unset means no TCP API. |

Access to the socket is administrator access. Every request on the TCP listener needs a [token](/docs/api-tokens). The listener speaks plain HTTP, so keep it on loopback and publish it through [Tailscale](/docs/tailscale) or your own TLS proxy.

## Secrets

| Key | Type | Default | Meaning |
| --- | --- | --- | --- |
| `secrets.identityFile` | path | the systemd credential `organism-secrets-identity` | A file holding one age identity. |

Leaving out the whole `secrets` section means there is no identity, so apps cannot have secrets. Writing `"secrets": {}` means "read the systemd credential".

## Storage credentials

| Key | Type | Default | Meaning |
| --- | --- | --- | --- |
| `storageCredentials.mode` | `"shared"`, `"prefix"` or `"bucketPerApp"` | see below | Which bucket credentials each app holds. |
| `storageCredentials.backend` | `"aws"`, `"seaweedfs"`, `"minio"` or `"r2"` | none | The store whose admin API issues the keys. `r2` goes with `bucketPerApp`, the rest with `prefix`. |
| `storageCredentials.adminAccessKeyId` | string | the daemon's own key | The identity that issues keys. Not for `r2`. |
| `storageCredentials.adminSecretKeyFile` | path | none | That identity's secret. Set both or neither. |
| `storageCredentials.accountId` | string | none | Cloudflare account. Required by `r2`, refused elsewhere. |
| `storageCredentials.apiTokenFile` | path | none | Cloudflare API token. Required by `r2`, refused elsewhere. |

The two secret files must be owned by the daemon's user and readable by no one else. `prefix` and `bucketPerApp` need the `secrets` section. `minio` and `seaweedfs` need `endpoint`. MinIO is not recommended: on Linux, workerd can fail to join its cluster or renew its lease on it.

If the section is missing, a new Organism refuses to start. One that already has apps runs as `shared` and logs a warning.

## Resources

| Key | Type | Default | Meaning |
| --- | --- | --- | --- |
| `budget.memoryMb` | integer above 0 | required | Memory shared out among apps. |
| `limits.mode` | `"cgroup"` or `"none"` | `"cgroup"` | Whether the kernel enforces each app's limit. |
| `limits.maxRequestBodyBytes` | integer | `1073741824` | Largest request body an app accepts. 1 GiB is also the maximum. |
| `portRange.first`, `portRange.last` | ports | `20000`, `29999` | Loopback ports for apps, four each. Set both together. |
| `rollTimeoutSeconds` | integer above 0 | `120` | How long a new version may take to become ready before the deploy fails. |
| `d1.migrationTimeoutSeconds` | integer above 0 | `120` | Time limit for [D1](/docs/d1) migrations in a deploy. |
| `operator.maxBodyBytes` | integer above 0 | `104857600` | Largest body for the D1, KV and R2 management commands. |

[Resources](/docs/resources) explains the budget and the port range.

## Sandbox

| Key | Type | Default | Meaning |
| --- | --- | --- | --- |
| `sandbox.mode` | `"landlock"` or `"none"` | `"landlock"` | Whether each app's process is confined. |
| `sandbox.readPaths` | list of paths | `[]` | Extra host paths every app's process may read. |
| `sandbox.apiApps` | list of app names | `[]` | Apps that may connect to `api.listen`, such as the [console](/docs/observability). |

The daemon refuses a `readPaths` entry that would expose its data directory, the secrets identity, the tunnel token or the API socket.

## Tailscale

Without this section Organism joins no tailnet. An empty section, `{}`, turns it on with the defaults. See [Tailscale](/docs/tailscale).

| Key | Type | Default | Meaning |
| --- | --- | --- | --- |
| `tailscale.hostname` | DNS label | `"organism"` | The node's name when it first joins. |
| `tailscale.tags` | list | `["tag:organism"]` | The node's tags. |
| `tailscale.serviceTags` | list | `["tag:organism-svc"]` | Tags for each worker's service. |
| `tailscale.apiService` | string | unset | Publishes the API as a service of this name. Needs `api.listen`. |
| `tailscale.apiServiceTags` | list | none | Tags for the API's service. Required with `apiService`. |
| `tailscale.port` | port | `0`, a random one | UDP port for direct connections. |
| `tailscale.apiUrl` | URL | `"https://api.tailscale.com"` | For testing only. |

## Public hostnames

Without this section no app may have a public hostname. See [public hostnames](/docs/public-hostnames).

| Key | Type | Default | Meaning |
| --- | --- | --- | --- |
| `public.domains` | list of domains | required | Each public hostname is one label under one of these. |
| `public.tunnelTokenFile` | path | required | The Cloudflare Tunnel's token. |
| `public.pingap.listen` | loopback address and port | required | Where the local proxy listens. Must be outside `portRange`. |

## Environment variables

Credentials come from the daemon's environment, never from the file.

| Variable | Use |
| --- | --- |
| `AWS_ACCESS_KEY_ID`, `AWS_SECRET_ACCESS_KEY` | Bucket credentials. Required. |
| `AWS_SESSION_TOKEN` | Optional session token. |
| `ORGANISM_TAILSCALE_CLIENT_SECRET` | Required with a `tailscale` section. |
| `ORGANISM_API_TOKEN` | An optional emergency administrator token for the TCP API. |
| `ORGANISM_CONFIG` | Path of the config file. |

Organism does not pass these on to apps. Each workerd process starts with a cleared environment.

## Keys that were removed

The daemon refuses to start if it finds a `containers` section, `secrets.listen` or `budget.placementWeight`. Delete them.
