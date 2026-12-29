# Security

Organism is built for one operator running their own apps on their own Linux host. It assumes app code may have exploitable bugs and limits what a compromised app can reach. It is not a boundary for hostile tenants, so do not use it to host code from people who distrust each other.

Each app runs in its own workerd process. By default that process is confined by Landlock, a Linux kernel feature that lets a process give up access to files and network ports. You also choose whether each app gets a storage key of its own. The sandbox protects the host, and scoped keys protect the bucket.

::Diagram{name="trust" caption="The app is the boundary, not the worker." text="On a trusted host, app A and app B each run in their own sandbox. Two workers in app A share one process and its data. Landlock blocks app A and app B from each other, and from organismd, which holds the credentials and serves the API."}

## Trust boundaries

| Party | Trusted with |
| --- | --- |
| The host, its root user, and other processes that can reach loopback | Everything |
| The daemon, `organismd` | Bucket credentials, the secrets identity, every app |
| The holder of an admin API token, or of access to the daemon's Unix socket | Everything the daemon can do |
| The holder of a deploy token | One Alchemy stack and its named stages, including their secrets |
| An app | Its own data, its own secrets, and the network described below |
| Visitors | Whatever your ingress and the worker allow |

The app is the unit of isolation. Workers joined by service bindings deploy as one app, so they share a process, storage and a storage key. A Tailscale grant that reaches one of an app's services can reach every routed worker in that app. Put workers that need separate trust in separate apps. [Architecture](/docs/architecture) explains how workers are grouped.

## What workerd provides and what Organism adds

workerd runs each worker in a V8 isolate and gives it only the bindings in its configuration. Isolates can have bugs, so Organism plans for what happens after an escape. It adds:

- A separate process for each app, started with a cleared environment.
- A Landlock ruleset for each process, applied before workerd starts.
- `no_new_privs`, so the process cannot gain privileges by running another program.
- A memory limit through cgroup v2, by default. See [Configuration](/docs/configuration).
- A storage key limited to the app's own data, in the scoped credential modes.

These processes run as the daemon's Unix user, so without the sandbox an escaped worker would have that user's access to the host.

## What the sandbox allows

Landlock denies everything it handles unless a rule allows it.

| Resource | Allowed | Denied |
| --- | --- | --- |
| App files | Read and write in the instance's own data directory | Other apps' directories and the rest of `dataDir` |
| System files | Read and execute workerd, `/nix/store`, `/usr`, `/lib`, `/lib64` and `/bin`; read selected name-resolution, TLS and machine information | Other paths, unless you add them to `readPaths` |
| Execution | Programs in the system paths above | Files the app wrote to its data directory |
| TCP listen | One cluster port belonging to this instance | Every other port |
| TCP connect | Ports outside `portRange`, except the API port | Other apps, the app's own public port, and the API |
| Processes | Signals within the sandbox | Signals to processes outside it |
| Unix sockets | The host's name-resolver sockets | Other path-based sockets and abstract sockets outside the sandbox |

The daemon opens the app's public and management listeners itself and passes them to workerd. During a rolling deploy, the old and new instances may connect to each other's cluster port, because workerd needs that to hand over Durable Objects. If the bucket endpoint is on loopback, its port is always allowed.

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

The sandbox needs Landlock ABI 9, which arrived in Linux 7.1, and Landlock must be enabled in the kernel. The daemon refuses to start if the kernel cannot provide it. It also refuses if:

- `portRange` overlaps the kernel's ephemeral port range.
- A path every app may read overlaps `dataDir`.
- A path every app may read contains the secrets identity, the Cloudflare Tunnel token or the API socket.

On macOS or an older kernel you must opt out explicitly:

```jsonc
{ "sandbox": { "mode": "none" } }
```

That removes the host boundary, so use it only for development. `organismctl status` prints a warning while it is set. When the sandbox is on, `journalctl -k` shows each denied access.

## Network egress

Workers can make outbound connections to the public internet, loopback, your LAN and your tailnet. This is wider than workerd's default, which allows only public addresses. It suits a homelab, but it means a server-side request forgery bug can reach local services too. Put authentication on them.

Two limits apply:

- Organism's workerd configuration always denies link-local addresses and known cloud metadata addresses: `169.254.0.0/16`, `fe80::/10`, `fd00:ec2::254` and `100.100.100.200`.
- Landlock denies the TCP ports in `portRange` and the API port on every host, not only on loopback.

The first limit is enforced inside workerd, so it holds for worker code but not for native code after an escape. Landlock filters TCP by port only. It does not filter by address, and Organism's ruleset does not filter UDP. There is no per-app egress allowlist.

## Storage credentials

The sandbox does not limit what a storage key can do. `storageCredentials.mode` does:

| Mode | Backends | What an app's key reaches |
| --- | --- | --- |
| `shared` | Any | The daemon's own credentials: every app's data and Organism's state |
| `prefix` | `minio`, `aws`, `seaweedfs` | Only the app's prefix in the shared bucket |
| `bucketPerApp` | `r2` | Only the app's own bucket |

```jsonc
{
  "secrets": { "identityFile": "/run/secrets/organism-identity" },
  "storageCredentials": { "mode": "prefix", "backend": "aws" }
}
```

Use a scoped mode whenever your store supports one. In `shared` mode, an escaped worker can read, change or delete every app's data. A new installation must choose a mode before it will start. An existing one with apps and no setting continues in `shared` mode with a warning.

In the scoped modes, Organism tests each new key before use. The key must work inside its own area and be refused outside it. An app that is new under a scoped mode does not start with a key that fails.

There is one exception to watch for. When you switch an existing installation from `shared` to `prefix`, an app whose new key fails keeps running on the daemon's credentials. Its storage credential state is then `error`. Check `organismctl status` after switching, fix the cause, and run:

```sh
organismctl app rotate-storage-credentials shop
```

The same command replaces a key you think has leaked, without restarting the app. You cannot switch to `bucketPerApp` while apps exist, because Organism does not copy their data.

The daemon keeps broad credentials of its own in every mode. Protect its environment and any admin key files.

## What is not protected

- **A compromised host.** Root can read process memory and change the daemon. Other local processes may be able to reach an app's loopback port.
- **An app from itself.** After an escape, an attacker has that app's data, secrets and storage key.
- **Workers in the same app from each other.**
- **Forged identity from the host.** A process that can reach an app's port can send any `Tailscale-User-*` header. Restrict local users and other proxies.
- **Traffic on the raw API port.** `api.listen` serves plain HTTP. Keep it on loopback or a private network, or serve it through [Tailscale](/docs/tailscale).
- **Abuse and denial of service.** Organism has no request rate limits. Set them at your public edge.
- **Data in the bucket.** Organism seals secrets, but not ordinary app data. Use your store's encryption at rest if you need it.
