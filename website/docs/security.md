# Security

Organism is built for one operator running their own apps on their own Linux host. It assumes that app code may have exploitable bugs, and limits what a compromised app can reach. **It is not a boundary for hostile tenants**, so do not use it to host code from people who distrust each other.

::Diagram{name="trust" caption="The app is the boundary, not the worker." text="On a trusted host, app A and app B each run in their own sandbox. Two workers in app A share one process and its data. Landlock blocks app A and app B from each other, and from organismd, which holds the credentials and serves the API."}

## Trust boundaries

| Party | Trusted with |
| --- | --- |
| The host, its root user, and other processes that can reach loopback | Everything |
| The daemon, `organismd` | Bucket credentials, the secrets identity, every app |
| An admin API token, or access to the daemon's Unix socket | Everything the daemon can do |
| A deploy token | One Alchemy stack and its named stages, including their secrets |
| An app | Its own data, its own secrets, and the network described below |
| Visitors | Whatever your ingress and the worker allow |

Workers joined by service bindings are one [app](/docs/architecture#apps-and-workers), so they share a process, data and a storage key.<!-- agents --> A Tailscale grant that reaches one of an app's services can reach every routed worker in that app. Put workers that need separate trust in separate apps.<!-- /agents -->

## What the sandbox allows

workerd isolates each worker in V8, but isolates can have bugs. Organism therefore confines each app's process with Landlock, a Linux kernel feature, and gives it a cleared environment and a [memory limit](/docs/resources).

| Resource | Allowed | Denied |
| --- | --- | --- |
| Files | Its own data directory; read-only system paths such as `/usr`, `/lib` and `/nix/store` | Other apps' data and everything else, unless listed in `readPaths` |
<!-- agents -->
| Running programs | Programs in the system paths | Files the app wrote |
<!-- /agents -->
| TCP listen | One internal port of its own | Every other port |
| TCP connect | Ports outside `portRange`, except the API and Pingap ports; with `tailscale.appMachines` on, only the few workerd needs | Other apps, the API and Pingap |
<!-- agents -->
| Other internet sockets | UDP | Every other protocol, such as MPTCP and SCTP, plus `io_uring` and TCP Fast Open, which could get around the TCP rules |
<!-- /agents -->
<!-- agents -->
| Signals and Unix sockets | Its own processes, and the host's name resolver | Everything else |
<!-- /agents -->

<!-- agents -->
If the bucket endpoint is on loopback, its port is always allowed.
<!-- /agents -->

```jsonc
{
  "sandbox": {
    "mode": "landlock",
    "readPaths": ["/opt/certs"],
    "apiApps": ["console"]
  }
}
```

`readPaths` applies to every app, so keep it narrow. `apiApps` names apps that may connect to the TCP API. They still need an [API token](/docs/api-tokens).

## Kernel requirements

The sandbox needs Linux 7.1 or newer with Landlock enabled (ABI 9). The daemon refuses to start without it.<!-- agents --> It also refuses if `portRange` overlaps the kernel's ephemeral ports, or if a path that apps may read would expose `dataDir`, the secrets identity, the Cloudflare Tunnel token or the API socket.<!-- /agents -->

On macOS or an older kernel you must turn the sandbox off:

```jsonc
{ "sandbox": { "mode": "none" } }
```

> Without the sandbox, an escaped worker has the daemon user's access to the host. Use this only for development.

`organismctl status` prints a warning while the sandbox is off. When it is on, `journalctl -k` shows each denied access.

## Network egress

Workers can connect to the public internet, loopback, your LAN and your tailnet. A server-side request forgery bug can therefore reach your local services, so put authentication on them. Link-local and cloud metadata addresses are blocked, and so are other apps, the API and the Pingap port. There is no per-app egress allowlist.

<!-- agents -->
Two limits apply:

- workerd denies link-local addresses and known cloud metadata addresses: `169.254.0.0/16`, `fe80::/10`, `fd00:ec2::254`, `fd20:ce::254`, `fd00:c1::a9fe:a9fe`, `fd00:42::42`, `100.100.100.200` and `168.63.129.16`. This does not hold for native code after an escape.
- Landlock denies the TCP ports in `portRange`, the API port and the [Pingap](/docs/public-hostnames) port, on every host.

With `tailscale.appMachines` on, an app's outbound calls go through its own filter process, and Landlock then lets the app's own process connect only to the bucket endpoint's port, the daemon's own storage endpoint, its peer during a deploy and, for apps in `apiApps`, the API.

Landlock limits ports, not addresses, and does not limit UDP. Native code after an escape can therefore still reach any host on the bucket endpoint's port (any https server if that is 443) and send UDP anywhere. There is no per-app egress allowlist.
<!-- /agents -->

## Storage credentials

The sandbox does not limit what a storage key can do. `storageCredentials.mode` does:

| Mode | Backends | What an app's key reaches |
| --- | --- | --- |
| `shared` | Any | Every app's data and Organism's state |
| `prefix` | `aws`, `seaweedfs`, or `minio` ([not recommended](/docs/configuration#storage-credentials)) | Only the app's prefix in the shared bucket |
| `bucketPerApp` | `r2` | Only the app's own bucket |

```jsonc
{
  "secrets": { "identityFile": "/run/secrets/organism-identity" },
  "storageCredentials": { "mode": "prefix", "backend": "aws" }
}
```

Use a scoped mode whenever your store supports one. In `shared` mode, an escaped worker can read, change or delete every app's data. A new installation must choose a mode before it will start. An existing one with no setting continues in `shared` mode with a warning. You cannot switch to `bucketPerApp` while apps exist.

Organism tests that each new key works inside its own area and is refused outside it. A new app whose key fails does not start.

<!-- agents -->
> When you switch an existing installation from `shared` to `prefix`, an app whose new key fails keeps running on the daemon's credentials. Look for a storage credential state of `error` in `organismctl status`, fix the cause, and run the command below.
<!-- /agents -->

```sh
organismctl app rotate-storage-credentials shop
```

The same command replaces a key you think has leaked, without restarting the app.

The daemon keeps broad credentials of its own in every mode. Protect its environment and any admin key files.

## What is not protected

- **A compromised host.** Root can read process memory and change the daemon.
- **An app from itself.** After an escape, an attacker has that app's data, secrets and storage key.
- **Workers in the same app from each other.**
- **Forged identity from the host.** A local process that can reach an app's port can send any `Tailscale-User-*` header. Restrict local users and other proxies.
- **Traffic on the raw API port.** `api.listen` serves plain HTTP. Keep it on loopback or a private network, or serve it through [Tailscale](/docs/tailscale).
- **Abuse and denial of service.** Organism has no request rate limits. Set them at your public edge.
- **Reply length.** Organism [compresses replies](/docs/workers#compression), so one that mixes a secret with an attacker's text is open to BREACH.
- **Data in the bucket.** Organism encrypts secrets, but not ordinary app data. Use your store's encryption at rest if you need it.
