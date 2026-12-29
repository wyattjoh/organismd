# Install

Organism needs an x86_64 Linux host with a recent kernel, an S3 bucket, and two programs: `organismctl`, which is also the daemon, and `workerd`. The [Nix](https://nixos.org/download) flake provides both.

## The Nix flake

| Output | Use |
| --- | --- |
| `organismctl` | The command-line tool and the daemon. This is the default package. |
| `workerd` | The exact workerd release this version needs. |
| `nixosModules.organism` | Runs the daemon as a service on [NixOS](#nixos). |

Try it without installing anything:

```sh
nix run github:wyattjoh/organismd -- --version
nix shell github:wyattjoh/organismd#organismctl \
  github:wyattjoh/organismd#workerd
```

Or install both programs:

```sh
nix profile install github:wyattjoh/organismd#organismctl \
  github:wyattjoh/organismd#workerd
```

Nix needs the `nix-command` and `flakes` features turned on. It builds `organismctl` from source, so the first run takes a while. To pin a version, add a tag or commit, as in `github:wyattjoh/organismd/<commit>`.

## What the host needs

- **Linux 7.1 or newer, with Landlock enabled.** The daemon confines each app with Landlock and refuses to start without it, unless you set `sandbox.mode` to `"none"`. Read [security](/docs/security) before you do that.
- **cgroup v2.** Memory limits need a cgroup subtree that the daemon owns. The NixOS module and the systemd unit below set this up. A daemon started from a shell usually has none and refuses to start until you set `limits.mode` to `"none"`. See [resources](/docs/resources).
- **The matching workerd.** The daemon accepts one exact workerd release, so take both programs from the same flake version.

## The bucket

Create the bucket yourself. The store must support conditional writes, and its listings must show earlier writes and deletes at once. AWS S3 and SeaweedFS both do.

> Use one bucket per Organism. Do not add lifecycle or expiry rules, except one that aborts incomplete multipart uploads. A missing object can be a missing part of an app's database.

The daemon reads its bucket credentials from the environment variables `AWS_ACCESS_KEY_ID`, `AWS_SECRET_ACCESS_KEY` and, optionally, `AWS_SESSION_TOKEN`.

You must also choose which storage key each app gets, with `storageCredentials.mode`:

| Mode | What each app holds | Stores |
| --- | --- | --- |
| `prefix` | Its own key, which reaches only its own data | AWS S3, SeaweedFS 4.32 or newer |
| `bucketPerApp` | Its own bucket and key | Cloudflare R2 |
| `shared` | The daemon's key, which reaches everything | Any |

Use `prefix` or `bucketPerApp` for anything you care about. An Organism that already has apps cannot be switched to `bucketPerApp`.

## The secrets identity

Organism encrypts app secrets and scoped storage keys with an [age](https://age-encryption.org) identity:

```sh
nix shell nixpkgs#age -c age-keygen -o organism-identity
chmod 600 organism-identity
```

Keep a copy away from this host. If you lose the file, nothing sealed with it can be read again. See [secrets](/docs/secrets).

## NixOS

Import the module from the flake:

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

`settings` takes the [configuration](/docs/configuration) keys. Write paths to secret files as strings. A Nix path would copy the secret into the world-readable store.

The module does not open a TCP port. For [Tailscale](/docs/tailscale) or [public hostnames](/docs/public-hostnames), add their programs through `extraPackages`.

## Other Linux distributions

Install both programs from [the flake](#the-nix-flake). Then create an `organism` system user, write `/etc/organism/organism.jsonc` with `"dataDir": "/var/lib/organism"` and `"secrets": {}`, and add this unit. Change the `/nix/var/nix/profiles/default/bin` paths to your profile's; the service user must be able to read them.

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

# The daemon looks for this subgroup name.
Delegate=yes
DelegateSubgroup=organismd
# Keep the service up when one app runs out of memory.
OOMPolicy=continue

KillMode=mixed
TimeoutStopSec=180
Restart=on-failure
# Longer than the bucket lease.
RestartSec=40
NoNewPrivileges=yes

[Install]
WantedBy=multi-user.target
```

Do not add `MemoryDenyWriteExecute`, because workerd compiles code at run time.

## First start

```sh
systemctl status organism
sudo -u organism organismctl status --socket /run/organism/organismd.sock
```

A new Organism prints `No Apps.` and its sandbox and storage modes. If the daemon does not start, its log names the setting to fix. Anyone who can open the socket is an administrator.

Now [create a token](/docs/api-tokens) and [deploy your first app](/docs/quick-start).

## Stopping and restarting

Restarting the daemon restarts every app. A clean stop can take over a minute while requests finish, and the next start is immediate. After a crash, a new daemon must wait up to 35 seconds for the [bucket lease](/docs/state-and-recovery) to expire.

## macOS for development

The daemon runs on Apple silicon Macs without confinement or memory limits. There is no package, so build it from a checkout with Rust and the Cap'n Proto compiler:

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

If the daemon is killed outright on macOS, look for `workerd` processes it left running.
