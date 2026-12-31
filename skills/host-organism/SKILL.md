---
name: host-organism
description: Set up organismd on a Linux server so you can host your own Organism, from host checks to a verified API token.
disable-model-invocation: true
---

# Host an Organism on a server

## Goal

Run organismd as a supervised service on the user's Linux server, backed by their own bucket, with an API that the machines that deploy can reach. Finish with an empty, healthy Organism ready for its first deploy.

## Completion criteria

- The service is enabled at boot and active, and `organismctl status`, run on the host over the API socket, answers with the sandbox and storage-credential modes the user approved.
- The service comes back healthy after one restart.
- From a machine that will deploy, `GET /status` on the API address answers 200 with a token and 401 without one.
- The user has confirmed that a copy of the secrets identity exists away from both the host and the bucket.
- Report the API address, the config and credential paths, how the bucket gets backed up, every protection left off and why, and anything not verified.

## Boundaries

- Inspect the host read-only, present the plan, and change the host only once the user approves it. A kernel change, a reboot, a firewall rule, a tailnet policy edit, and a DNS or tunnel change each need their own approval.
- Leave `sandbox.mode` at `landlock` and `limits.mode` at `cgroup`. When the host can't support one, fix the host; set `none` only if the user accepts what it exposes. Use `shared` storage credentials on the same terms.
- Give the Organism a bucket of its own. If the chosen bucket holds `_organism/`, an Organism already lives there and starting a daemon takes it over: stop and ask whether this is a recovery. Any other content also needs the user's decision.
- An existing identity file, config, or data directory belongs to an earlier install. Reuse it or ask; a replaced identity makes everything sealed with it unreadable.
- Have the user put bucket keys, OAuth secrets, and tunnel tokens into their files on the host themselves. Check those files by owner, mode, and variable name, never by printing their contents. Keep secrets out of the config file, the Nix store, command lines, and the conversation.
- Keep `api.listen` on loopback, since it serves plain HTTP. Machines elsewhere reach it through Tailscale or a TLS proxy.

## Documentation

The published docs hold the exact commands, unit file, and config keys. Read [install](https://organismd.dev/docs/install.md) and [the secrets identity](https://organismd.dev/docs/secrets.md) before planning, and these when they apply:

- [Configuration](https://organismd.dev/docs/configuration.md): any key beyond the install example.
- [Tailscale](https://organismd.dev/docs/tailscale.md): private HTTPS addresses for Workers and the API.
- [Public hostnames](https://organismd.dev/docs/public-hostnames.md): serving Workers on the internet through a Cloudflare Tunnel.
- [Troubleshooting](https://organismd.dev/docs/troubleshooting.md): the daemon refuses to start; its log names the setting.
- [State and recovery](https://organismd.dev/docs/state-and-recovery.md): moving an Organism that already has Apps to this host.

In an organismd checkout, the same pages are under `website/docs/`.

Call the Skill tool with "operate-organism" for the detail behind them. Its storage credentials reference is required reading for this task: it gives the permissions the admin identity needs on each store. Its NixOS, Tailscale and public hostnames references apply when the plan includes them.

## Check the host

Confirm which machine is the target and how to run commands on it, then establish:

| Requirement | Evidence |
| --- | --- |
| x86_64 Linux 7.1 or newer | `uname -mr` |
| Landlock enabled | `landlock` in `/sys/kernel/security/lsm` |
| cgroup v2 | `stat -fc %T /sys/fs/cgroup` prints `cgroup2fs` |
| systemd 254 or newer, for `DelegateSubgroup` | `systemctl --version` |
| Nix with `nix-command` and `flakes` | `nix flake metadata github:wyattjoh/organismd` |
| App ports (20000-29999 by default) below the ephemeral range | `sysctl net.ipv4.ip_local_port_range` |
| Memory for the budget, with room to spare | `free -m` |
| No earlier install | `organism` unit and user, `/etc/organism`, `/var/lib/organism` |

A deploy briefly runs two Instances of an App, so the budget must leave memory for that, the daemon, and whatever else the host runs.

## Agree on the plan

Ask only what the host can't answer, leading with the recommendation:

1. **Service**: the flake's NixOS module on NixOS, in the user's own system configuration; the documented systemd unit on any other distribution.
2. **Bucket**: the store decides `storageCredentials`: `prefix` on AWS S3 or SeaweedFS 4.32 or newer, `bucketPerApp` on Cloudflare R2. R2 is a choice for good, since an Organism with Apps can't switch to `bucketPerApp`. The spelling of `bucket`, `endpoint`, and `region` is also permanent, because together they identify the Organism.
3. **Reach**: Tailscale, with `tailscale.apiService` publishing the API, unless the user has another private network and TLS proxy. Without either, Workers and the API answer only on the host's loopback.
4. **Public hostnames**: off unless the user asks for them.
5. **Memory budget**: from the host check.

Present the resulting config, the files and accounts to create, the commands that need root, and what the user must do in the AWS, Cloudflare, or Tailscale console.

## Install

Order matters here:

1. Pin one commit of the flake and take `organismctl` and `workerd` from it together; the daemon accepts exactly one workerd release. Outside NixOS, install them into a profile the service user can read, such as `/nix/var/nix/profiles/default`, not one in a login user's home.
2. Create the secrets identity, then have the user back it up before anything is sealed with it.
3. Have the user write the bucket credentials, and any others the plan needs, into root-owned files with mode 0600. A file that the config names by path (`adminSecretKeyFile`, `apiTokenFile`, `tunnelTokenFile`) must belong to the service user instead.
4. Write the config, with `"secrets": {}` so the identity arrives as the systemd credential, and then the unit or module. Outside NixOS, the service user must be able to read the config file.
5. Start the service and read its log until `organismctl status` answers, for at most two minutes. The first start in a scoped mode also issues, tests, and revokes a throwaway storage key, so a failure there points at the admin identity's permissions.

When a start fails, fix the cause the log names. A bucket reported as leased by another organismd is either in use or recovering from a crash: find the other daemon or wait out the lease, and leave the lease object alone.

## Verify and hand off

Restart the service once and check status again. A clean stop can take over a minute.

Have the user mint a token on the host, as a user who can open the socket, so that its value reaches only them:

```sh
sudo -u organism organismctl token create --name laptop --admin --socket /run/organism/organismd.sock
```

Check the API from the deploying machine with the token in its environment. For CI, recommend a deploy token scoped to one stack and stage ([API tokens](https://organismd.dev/docs/api-tokens.md)).

Close with what the user now owns:

- **Backups**: the whole bucket, the identity, and the config, as [backups and upgrades](https://organismd.dev/docs/maintenance.md) describes. No lifecycle or expiry rules on the bucket, except one that aborts incomplete multipart uploads.
- **Upgrades**: both programs from one new commit, then a restart, which takes every App offline until it is restored.
- **Next step**: run `/setup-organism` (Codex: `$setup-organism`) in an Alchemy project to point it at this Organism. Deploying an App is the `organismd` skill's job.
