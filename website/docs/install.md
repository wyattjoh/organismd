# Install

Organism runs as one daemon, `organismd`, on one Linux host. It needs three things: a recent kernel, an S3 bucket, and the `organismctl` and `workerd` binaries. The daemon and the command-line client are the same program: `organismctl daemon` starts the daemon.

To try it quickly, follow the [quick start](/docs/quick-start). This page covers a host you intend to keep.

## What the host needs

**An x86_64 Linux machine.** The Nix packages are built for `x86_64-linux` only. macOS on Apple silicon works for development, as described below.

**Linux 7.1 or newer, with Landlock enabled.** Organism confines each app's process with Landlock, a kernel feature that limits which files and ports a process can reach. It needs Landlock ABI 9. The daemon refuses to start on an older kernel unless you set `sandbox.mode` to `"none"`, which turns the confinement off. See [security](/docs/security) before you do that.

**cgroup v2.** Memory limits use control groups, and the daemon must own a subtree of them. The NixOS module and the systemd unit below arrange this. If you start the daemon by hand from a shell, it usually has no such subtree and refuses to start until you set `limits.mode` to `"none"`. See [resources](/docs/resources).

**The right workerd.** Each Organism release is pinned to one workerd release. The daemon runs `workerd --version` at startup and refuses any other. Install both from the same source and you will not notice this.

## The bucket

Everything that must survive the host lives in an S3 bucket. Create the bucket yourself, because Organism never does. The store must support:

- conditional writes, which Organism uses for its lease and its records
- list and head requests that see earlier writes and deletes at once, which is how it confirms that a deleted app's data is gone

AWS S3 provides both, as does SeaweedFS, which the test suite runs against. Do not point Organism at a store with eventually consistent listing.

Give one bucket to one Organism. Only one daemon can hold a bucket at a time; a second one refuses to start. Do not add lifecycle or expiry rules to the bucket, other than one that aborts incomplete multipart uploads. A missing object can be a missing part of an app's database.

The daemon reads its bucket credentials from its environment: `AWS_ACCESS_KEY_ID`, `AWS_SECRET_ACCESS_KEY` and, optionally, `AWS_SESSION_TOKEN`. They never go in the config file.

You also choose how apps get to the bucket. A new Organism refuses to start until `storageCredentials` is set:

| Mode | What each app holds | Stores |
| --- | --- | --- |
| `prefix` | Its own key, which reaches only its own data | AWS S3, SeaweedFS 4.32 or newer |
| `bucketPerApp` | Its own bucket and key | Cloudflare R2 |
| `shared` | The daemon's key, which reaches everything | Any |

Use `prefix` or `bucketPerApp` for anything you care about. Both need a secrets identity, below. An Organism that already has apps cannot be switched to `bucketPerApp`.

## The secrets identity

Organism encrypts app secrets, scoped storage keys and secret values in deploy state with an [age](https://age-encryption.org) identity. Create one and keep a copy somewhere other than this host:

```sh
nix shell nixpkgs#age -c age-keygen -o organism-identity
chmod 600 organism-identity
```

If you lose this file, nothing sealed with it can be read again. See [secrets](/docs/secrets).

## NixOS

The flake exports a module. Add it as an input and import it:

```nix
{
  inputs.organism.url = "github:wyattjoh/organismd";

  outputs = { nixpkgs, organism, ... }: {
    nixosConfigurations.homelab = nixpkgs.lib.nixosSystem {
      system = "x86_64-linux";
      modules = [ ./configuration.nix organism.nixosModules.organism ];
    };
  };
}
```

```nix
# configuration.nix
{ pkgs, ... }:
{
  # Only if your release's default kernel is older than 7.1.
  boot.kernelPackages = pkgs.linuxPackages_latest;

  services.organism = {
    enable = true;
    environmentFiles = [ "/etc/organism/bucket.env" ];
    secretsIdentityFile = "/etc/organism/identity";
    settings = {
      bucket = "my-organism-bucket";
      region = "us-east-1";
      budget.memoryMb = 8192;
      api.listen = "127.0.0.1:8081";
      secrets = { };
      storageCredentials = { mode = "prefix"; backend = "aws"; };
    };
  };
}
```

`settings` takes the same keys as the [configuration file](/docs/configuration). Write paths to secret files as strings, not as Nix paths, which would copy the secret into the world-readable store.

The module creates an unprivileged `organism` user, keeps local state in `/var/lib/organism`, puts the admin socket at `/run/organism/organismd.sock`, delegates the cgroup subtree and hardens the unit. It does not create the bucket, change your kernel, or open a TCP port. Disabling the service deletes neither local state nor the bucket.

If you use [Tailscale](/docs/tailscale) or [public hostnames](/docs/public-hostnames), add their programs through `extraPackages`.

## Other Linux distributions

Install both packages with Nix:

```sh
nix profile install github:wyattjoh/organismd#organismctl github:wyattjoh/organismd#workerd
```

Then create an `organism` system user, write `/etc/organism/organism.jsonc`, and add a unit. This is a reduced form of what the NixOS module generates. Change the `/nix/var/nix/profiles/default/bin` paths to wherever your profile put the binaries; the service user must be able to read them.

```ini
[Unit]
Description=Organism daemon
Wants=network-online.target
After=network-online.target

[Service]
User=organism
Group=organism
ExecStart=/nix/var/nix/profiles/default/bin/organismctl daemon --config /etc/organism/organism.jsonc
Environment=PATH=/nix/var/nix/profiles/default/bin:/usr/bin:/bin
Environment=HOME=/var/lib/organism
Environment=XDG_RUNTIME_DIR=/run/organism
EnvironmentFile=/etc/organism/bucket.env
LoadCredential=organism-secrets-identity:/etc/organism/identity
StateDirectory=organism
StateDirectoryMode=0700
RuntimeDirectory=organism
RuntimeDirectoryMode=0700

# Memory limits: the daemon runs in a leaf and gives each app a sibling.
Delegate=yes
DelegateSubgroup=organismd
OOMPolicy=continue

KillMode=mixed
TimeoutStopSec=180
Restart=on-failure
RestartSec=40
NoNewPrivileges=yes

[Install]
WantedBy=multi-user.target
```

Three settings are easy to get wrong:

- `DelegateSubgroup` must be `organismd`. The daemon looks for that name.
- `OOMPolicy=continue` keeps systemd from stopping the whole service when one app exceeds its memory limit.
- Do not add `MemoryDenyWriteExecute`. V8, the JavaScript engine in workerd, compiles code at run time and needs executable memory.

With this unit, set `"dataDir": "/var/lib/organism"` and `"secrets": {}` in the config. An empty `secrets` section tells the daemon to read the systemd credential.

## First start

Check the service and then ask the daemon itself:

```sh
systemctl status organism
sudo -u organism organismctl status --socket /run/organism/organismd.sock
```

A new Organism prints `No Apps.` followed by its sandbox and storage modes. The socket belongs to the service user with mode `0600`, and anyone who can open it is an administrator.

If the daemon does not start, its log names the setting to fix. Checks that need no bucket run first, so a wrong kernel, binary or credential fails before the daemon takes the bucket.

Now [create a token](/docs/api-tokens) and [deploy your first app](/docs/quick-start).

## Stopping and restarting

On `SIGTERM` the daemon lets API requests finish for up to 60 seconds, then stops every app, giving each up to 10 seconds. A clean stop releases the bucket, so the next start is immediate.

After a crash the bucket stays leased until the lease expires. With the default 30-second lease, a new daemon can take over 35 seconds after the last renewal, which is why the unit waits 40 seconds before a restart. Hosts that share a bucket need clocks that agree to within a few seconds.

Restarting the daemon restarts every app. Organism does not keep workerd processes running across its own restart.

## macOS for development

The daemon runs on Apple silicon Macs, without confinement or memory limits, because both rely on Linux. There is no package for macOS. Build the daemon from a checkout with a Rust toolchain and the Cap'n Proto compiler, and take the matching workerd from npm:

```sh
npm install --prefix .workerd "@cloudflare/workerd-darwin-arm64@$(cat src/workerd-version)"
export PATH="$PWD/.workerd/node_modules/@cloudflare/workerd-darwin-arm64/bin:$PATH"
export AWS_ACCESS_KEY_ID=... AWS_SECRET_ACCESS_KEY=...
cargo run -- daemon --config organism.jsonc
```

The config must turn off both Linux features:

```jsonc
{
  "bucket": "my-dev-bucket",
  "api": { "listen": "127.0.0.1:8081" },
  "budget": { "memoryMb": 2048 },
  "storageCredentials": { "mode": "shared" },
  "sandbox": { "mode": "none" },
  "limits": { "mode": "none" }
}
```

On Linux, workerd processes die with the daemon however it ends. On macOS a daemon that is killed outright can leave them running, so look for stray `workerd` processes afterwards.
