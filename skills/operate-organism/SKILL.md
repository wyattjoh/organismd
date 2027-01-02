---
name: operate-organism
description: Operates a running organismd host with organismctl, covering configuration, API tokens, app data, storage credentials, the sandbox, sealed secrets, Tailscale and public hostnames. Use when administering or troubleshooting an Organism's host, daemon config or stored data, rather than deploying an app.
---

# Operate an Organism

## Goal

Answer the question or make the change on the running Organism the user named, using the behavior the references describe, and leave every App serving and its data intact.

## Completion criteria

- The target host and Organism are confirmed, and `organismctl status` was read before and after any change.
- After a change, every App that was healthy is healthy again, and the thing the user asked for is observed working, not inferred from an exit code.
- Report what changed, which Apps were interrupted, and anything left for the user to do in the AWS, Cloudflare or Tailscale console.

## Boundaries

- Reading status, logs, config key names and an App's settings needs no approval. Every change does, with its interruption stated: a daemon restart stops every App until it is restored, a memory or `env` change Rolls one App, and an export or import of a class's Durable Objects keeps its App down until it ends. An import that fails while it writes leaves the App stopped until someone repeats or discards it. Get approval before `do import --replace`, which can't be undone (export the class first), before `organismctl cloudflare export`, which takes a Cloudflare Worker down, and before passing `--yes` to it.
- Deleting an App deletes its whole Prefix and all its data, with no undo. Get approval for the exact App name, and never delete to fix a fault. A failed or timed-out delete may still be running: read its state before anything else.
- Treat the bucket as organismd's. Leave `_organism/`, the leases and each App's ownership records alone, and use `organismctl d1`, `kv`, `r2` and `do` for App data. A file that `do` or `cloudflare export` writes holds that data unencrypted: agree where it goes, and keep its contents out of the conversation.
- Keep the secrets identity as it is. Nothing can move an Organism to a new one, and what the old one sealed becomes unreadable.
- `organismctl app show --json` prints environment values, and `token create` prints a token once. Keep both, and the contents of credential files, out of the conversation.
- An App that Alchemy manages takes its lasting settings from its stack. Change them there; an `organismctl` change lasts until the next deploy that changes the App, and an unchanged deploy doesn't put the stack's value back.

## References

Read the one that covers the task before acting:

| Task | Reference |
| --- | --- |
| How Apps, Instances, Prefixes, leases and the Registry fit together | [architecture](references/architecture.md) |
| Config, bucket and store requirements, App ports, starting the daemon | [daemon](references/daemon.md) |
| The NixOS module: ownership, hardening, stop and restart behavior | [NixOS](references/nixos.md) |
| Mint, scope or revoke API tokens | [API tokens](references/api-tokens.md) |
| An App's memory, `env`, Rolls, restarts, deletion or backup; D1, KV and R2 data; exporting and importing Durable Objects, also out of Cloudflare; the management HTTP API | [Apps and their data](references/apps.md) |
| Landlock, a denied path or port, a Worker's outbound network | [sandbox](references/sandbox.md) |
| Each App's storage key: modes, store permissions, rotation, moving off `shared` | [storage credentials](references/storage-credentials.md) |
| App secrets, sealed State, rotating what an older release stored in plaintext | [sealed State](references/sealed-state.md) |
| The tailnet node, service states, the API Service, Worker Access, policy and OAuth client | [Tailscale](references/tailscale.md) |
| Cloudflare Tunnel, Pingap and public hostnames | [public hostnames](references/public-hostnames.md) |
| Data left by a celld-era release | [migrate from celld](references/migrate-from-celld.md) |

For an error message, start with [troubleshooting](https://organismd.dev/docs/troubleshooting.md). Every config key is listed in [configuration](https://organismd.dev/docs/configuration.md). When a reference and the installed release disagree, the release wins: check `organismctl --help` and the daemon's log.

To set up a new host, tell the user to run `/host-organism` (Codex: `$host-organism`). To deploy an App, call the Skill tool with "organismd".
