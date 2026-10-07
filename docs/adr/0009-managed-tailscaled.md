---
status: accepted
---

# Join a tailnet through a tailscaled organismd runs itself

An Organism that should be reachable on a tailnet needs a Tailscale node that can host Tailscale Services, serve HTTPS with Tailscale-issued certificates, and be driven from organismd without hand-configuring the host. organismd spawns and supervises its own `tailscaled` in userspace networking (`--tun=userspace-networking`), with its state under the data directory, its LocalAPI on a private socket in a short runtime directory (`$XDG_RUNTIME_DIR/organism-<hash>.sock`, else `/tmp/organism-<hash>.sock`, the hash taken from the data directory), and `--no-logs-no-support`, and drives it only over that LocalAPI and the Tailscale REST API. The operator gives organismd one OAuth client secret in `ORGANISM_TAILSCALE_CLIENT_SECRET`; when the node has no state, organismd mints a single-use, pre-authorized, tagged auth key from it and joins with `start` followed by `login-interactive`.

## Considered Options

- **A Rust SDK.** The official `tailscale-rs` crate (0.6.1) lists Services, Serve, HTTPS certificates and MagicDNS as unsupported, which is everything an App's service needs. Revisit when it supports them.
- **Go `tsnet` in-process, through `libtailscale`.** Brings a Go toolchain and cgo into the build and a Go runtime into the daemon, and Services are reachable only through an undocumented path. A crash in either runtime takes down every App's Ingress.
- **The host's own `tailscaled`.** Shares one identity, tag set and serve config with everything else on the host, so organismd would edit state it doesn't own and an operator's `tailscale serve` could break an App. It also lives outside the Bucket lease, so two hosts could advertise one Organism's services.
- **Handing `tailscaled` the client secret as its auth key.** The `tailscale` CLI resolves a `tskey-client-…` secret, not the daemon, which rejects it (`unable to validate API key`), so organismd mints keys itself.

## Consequences

- `tailscaled` is a runtime dependency only for an Organism with a `tailscale` config. The devenv pins it, and organismd refuses one older than 1.94 at start ([ADR 0010](0010-services-proxy-to-one-node.md) raises this to 1.98.9), the way it refuses a mismatched celld. LocalAPI is not a stability-guaranteed interface; the version floor and pin bound that risk.
- `tailscaled` runs only while organismd holds the Bucket lease: it starts after the lease is taken, is killed with every Node when the fence fires, and stops after the Nodes drain on a clean stop. A `tailscaled` that exits on its own starts again with the Nodes' restart backoff.
- The node's identity is in the data directory, not the bucket, so a replacement host joins as a new device. Losing the state directory does too: the old device, tagged and not ephemeral, stays in the tailnet and the new one gets a `-N` hostname suffix. The OAuth client has no `devices:core` scope (least privilege), so the operator removes the stale device in the admin console.
- The socket lives outside the data directory because a deep data directory overflows `sun_path` (104 bytes on macOS, 108 on Linux) and `tailscaled` fails with `bind: invalid argument`. organismd refuses a socket path that would still overflow, and one another user owns, since the runtime directory may be shared.
- `--no-logs-no-support` is required for privacy and containment: `tailscaled`'s log policy ignores `--statedir` and writes under `~/.local/share/tailscale`. organismd also sets the process's `HOME` to the state directory and hands it none of its own credentials.
