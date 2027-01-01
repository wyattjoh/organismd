---
status: accepted
---

# Give each App its own Tailscale machine

The tailnet policy can say who may reach an App, but not what an App may reach: a Worker's call to the tailnet leaves through the host's own connection, so a grant for one App is a grant for all of them. Inbound, every Service of an App leads to one listener where the Router picks the Worker by `Host`, so a grant to one Worker reaches its siblings ([ADR 0019](0019-app-workers-share-one-trust-boundary.md)).

_Amends [ADR 0009](0009-managed-tailscaled.md), [ADR 0010](0010-services-proxy-to-one-node.md), [ADR 0019](0019-app-workers-share-one-trust-boundary.md), [ADR 0022](0022-worker-access-policies.md) and [ADR 0023](0023-stock-workerd-in-cluster-mode.md), for an Organism that turns App machines on. Without the setting nothing changes but the workerd binary on Linux._

## Decision

- **One machine per App**, run by its own `tailscaled` with the App's tags. It is the address of the Primary Worker and the source of the App's tailnet calls. Every other Worker keeps a Tailscale Service on the shared Tailnet node. An App's machine never hosts a Service: such a machine sends some calls from the Service's address and loses the replies (tailscale/tailscale#21511).
- **Opt-in** for the Organism; each App converts at its next Commit. A name is one device's or one Service's, so the Primary Worker's Service is withdrawn and its definition deleted before the machine joins. A Commit that changes the Primary Worker logs the machine out of the old name first, and only then gives that name to a Service. Both happen after the Commit is acknowledged, and finish after a restart from the App's record and the machine's state directory.
- **Tags are the App's to choose** (`appTags`), since the tailnet grants by tag: Apps whose machines have the same tags share every grant, in and out. With the one default tag only the Outbound filter would keep their calls apart.
- **organismd prints the policy the Apps need** (`organismctl tailnet policy`) and never applies it. The policy changes with every App, tag and destination, so one kept by hand falls behind; whether to grant it stays the operator's decision.
- **Machines are ephemeral**, so logging out frees the name and organismd needs no new Tailscale scope. The identity is kept in the data directory and, sealed as in [ADR 0017](0017-seal-redacted-values-in-alchemy-state.md), in the bucket, restored from there only under the Bucket lease. The copy holds the keys and the login profile, not what the machine serves, and is bound to its App. A machine starts only once organismd has looked for the copy, and a copy another host made since goes before the state in the data directory; one that can't be read is an error, and no new machine joins in its place. Before a machine logs out its copy is marked as leaving, and after it cleared, so organismd stopped in between has the old device log out, and never serve, before the machine joins again, on another host too. A device the tailnet has dropped meanwhile joins afresh under the same name, with a new address. `tailscaled` is kept from tying the state to the host's TPM, or the copy would be worth nothing elsewhere. Without a secrets identity there is no copy, and status says so. A machine that joins under any other name than its own is an error and serves nothing.
- **An App's machine lives as the App does.** It joins with a single-use key minted from the Client secret, as the Tailnet node does. A deploy keeps it, unless it changes the machine's tags or name: the machine then logs out and joins again, as another device. The key for new tags is minted first, so without one the old device stays, serving nothing. A delete drains the Instance, logs the machine out, then removes the sealed copy, and retries as other cleanup does, on another host by that copy. A fence kills it at once, and its filter with it.
- **One loopback listener per address.** organismd binds it, workerd inherits it, and it leads to one Worker behind that Worker's Access gate, whatever `Host` the caller sends. The Router keeps the public port, for public hostnames.
- **Outbound calls go through the Outbound filter**, a sandboxed process per App, reached over a private Unix socket. It refuses every tailnet destination the App did not declare. organismd refuses declarations while the Sandbox is off.
- **The filter calls the tailnet with LocalAPI `dial`** over the machine's private socket, so no proxy port is open. Its own check decides what may be dialed ([below](#outbound)).
- **Two things guard the sockets.** The machines' and filters' sockets lie in a folder only organismd's user can enter, since `tailscaled` leaves its own open to everyone. Landlock keeps Instances, which run as that user, off every `tailscaled` and every other App's filter: of these sockets an Instance is granted its own filter's, and a filter its own machine's.

### Outbound

**The filter's own check is the boundary, not `dial`.** `dial` connects from the host for some addresses it should decline, and answers 101 as for a success. The filter therefore dials only a literal IP address that LocalAPI status lists under `Peer`, or an approved Service's. It reads status again before every dial, including the second attempt it makes when a connection gets no answer, and before it sends another request on a connection it kept: unless the destination still has the address that was dialed, it dials again. Only a 101 counts as a success, but a 101 is no evidence that the target was allowed. "Dial it yourself" is a refusal.

Three addresses `dial` would reach, and why the filter refuses them:

- **A hidden peer's IPv6 address.** The policy hides the peer because the App may not reach it. `dial` would connect over the host's own route, as the host, which may be allowed: the very problem App machines exist to end. An unassigned tailnet IPv6 address goes the same way.
- **100.100.100.100.** It is Tailscale's resolver address, not a peer. On a host that runs Tailscale, that is what answers, so the App would use the host's view of the host's tailnet.
- **The machine's own address (`Self`).** `tailscaled` hands it to the host's loopback, where other Apps and the TCP API listen. The Sandbox denies an Instance those ports, unless it is allowed the TCP API; the filter must not give them back.

For these the tailnet policy is no second layer: the connection never crosses the tailnet as the App's, so the policy never judges it as such. For a visible peer it is one.

What a declaration reaches:

- **A Worker, on 443, with `fetch` or a WebSocket.** A raw `connect()` to it is refused, also when it is declared as a machine on this host: the filter takes forged caller-identity headers off HTTP calls, and could not in a raw stream.
- **A machine that holds a Worker's name decides.** It passes only if it is the one organismd itself records under that name. Otherwise the call is refused, whether or not a Service has the name too: anyone who may add a machine chooses its name. An App machine of another Organism is declared as a machine, on 443.
- **A machine, on the TCP ports declared,** from any Worker of the App. A raw stream can carry any header, so a destination must not trust identity headers on a port an App may `connect()` to.
- **Not Organism's own ports.** On the machines of this host (the shared node and every App machine) the filter refuses `portRange`, the TCP API and Pingap, since `tailscaled` passes a connection on to the host's loopback. Port 443 of an App machine is exempt, as Serve answers there. The same goes for a peer with an address of one of this host's interfaces, as the host's own `tailscaled` has, which the filter checks by trying to bind it. One it can't tell by that is a `tailscaled` in userspace networking, or in another network namespace. On other machines these ports are ordinary ones, unless this host may bind addresses it doesn't have (`net.ipv4.ip_nonlocal_bind`): then they are refused everywhere.

**A Commit that declares a destination is refused** when the Sandbox or `tailscale.appMachines` is off. Ignoring the declaration would answer a deploy with success and every call with a refusal. A record that already holds one still restores, whatever the settings say now: the App runs, and its destinations are refused.

One gap stays: a peer that vanishes between the check and the dial could still be dialed from the host. The check does not close this gap.

### Ports

An App's Port block stays as it is: four ports, two for each Slot. An App with machines on also owns **address blocks**, whole blocks of the same size from the same `portRange`, one for every two addresses. Address `i` (counted from 0 in the Commit's Worker order) of the Instance in a Slot has port `i % 2` of that Slot's half of address block `i / 2`.

- **The Registry record lists the address blocks**, beside `port`. The list is absent when empty, so existing records restore unchanged. Blocks need not be adjacent.
- **A Roll** keeps the blocks the App has and takes the other half of each, so the two Instances never share a port. The old Instance stops once neither the App's machine nor the shared node uses it, or after 10 seconds all the same; no App then gets its ports until both have left them. A Commit that needs more blocks reserves them while its candidate is private and records them with the Commit; a refused one releases them. One that needs fewer drops the last ones, which stay taken until the old Instance is gone.
- **A crash restart and a daemon restart** find the same ports from the record and the generation. A block whose ports something else took is replaced alone, by the next free one, and never during a Roll, as with the Port block; the record names the new one before the Instance is published.
- **No one else takes them.** Every check that keeps Apps and reserved ports apart works on whole blocks, and now counts address blocks too. A new or replacement block is never one the App itself already holds, which today's checks leave out. The blocks lie in `portRange`, so the Sandbox already refuses every Instance a connection to them, its own included.

## Evidence

Measured on Linux 7.3.9 with stock `tailscaled` 1.104.6 and workerd 1.20261201.1, against a local headscale 0.29.4.

- **Serve refuses a Unix socket target from an unprivileged user**, as organismd is: LocalAPI answers 401, `must be root, or be an operator and able to run 'sudo tailscale' to serve a path or Unix socket`. 1.98.9 has the same check (`ipn/localapi/serve.go:93-103`), and 1.106.7 accepts only root (`ipn/localapi/serve.go:98-120`, `ipn/ipnserver/actor.go:239-248`). Both were read, not run. As uid 0 in a user namespace the path worked, which organismd can't rely on, and Serve then sent `Host: localhost`.
- **Loopback targets work.** HTTPS and WebSocket from a second machine reached a Worker on an inherited listener. A false `Host` reached the address's own Worker, and Serve replaced forged `X-Forwarded-*` headers and removed a forged `Tailscale-User-Login`. In 30 switches to a new workerd under load, on one address of one machine, 0 of 78,297 requests failed. An open WebSocket stays with the old Instance.
- **`dial` carries HTTPS, WebSocket and raw TCP** to a visible peer; on a port the policy refuses it got no answer within 40 s. It answered "dial it yourself" and connected nowhere for loopback, LAN, 169.254.169.254, and public addresses, an unassigned tailnet IPv4 address and a hidden peer's.
- **`dial` connected from the host, and answered as for a success,** for a hidden peer's and an unassigned tailnet IPv6 address, 100.100.100.100 and the machine's own address, which leads to the host's loopback. Status listed none of these under `Peer`.
- **Landlock keeps a process of the same user to its granted sockets.** The `RESOLVE_UNIX` right (ABI 9) covers sockets with a path, reached directly, by symlink or through `/proc`; read and write rights don't. The abstract socket scope covers those without one, and the domain itself refuses to take a descriptor from another process. The Sandbox already uses all three.

## Considered Options

- **Unix sockets for the listeners.** Nothing but organismd's user could connect, and no ports would be needed. Rejected for the 401 above: organismd would have to run as root or be allowed `sudo tailscale`, and from 1.106.7 only root would do.
- **A larger Port block.** Every App would pay for the largest one, and recorded ports would fall in the wrong place of the new blocks.
- **Ports outside `portRange`, or picked by the kernel.** They would not survive a restart, and the Sandbox would not deny them.
- **A network namespace per App**, so that a connection from the host could not happen at all. The likely next step for hard isolation, but a redesign that this one leaves out.
- **Leaving outbound out** until `dial` declines every such address. The App's calls would go on leaving as the host, which is half of what this is for.

## Consequences

- **Unconfined local processes can connect to an address's port** and choose the `Host` and identity headers, as they can at the public port today. ADR 0022's rule stands: the host is trusted, and operators fence these ports from other local users.
- **Grant 443 only.** `tailscaled` passes a permitted connection to a port it does not serve on to the same port of the host's loopback, so a grant to a machine on every port reaches every listener there, other Apps' included. organismd therefore has the shared node and each machine answer every other TCP port with a 404; UDP is still passed on.
- An App with `n` addresses holds `1 + ceil(n / 2)` blocks: 33 at the limit of 64 Services, of the default range's 2,500. A range with none left refuses the Commit.
- An organismd from before this skips a Registry record that lists address blocks: its App is neither served nor shown. To go back, turn the setting off and Commit each App first.
- A grant to one Worker's address reaches only that Worker from outside. Workers of one App still call each other and share its data.
- An App whose machine was offline long enough, 30 to 60 minutes by Tailscale's documentation, comes back under its name with new addresses.
- **`dial` closes both directions when either side ends.** A raw TCP client that ends its side before it has read the reply loses it.
- **We build workerd for Linux ourselves.** The released workerd starts TLS only on sockets it opens itself, so behind the filter `connect()` with `secureTransport` `on` or `starttls` would fail, and with it database drivers that need TLS. Our patch (`nix/workerd-connect-tls.patch`) lets workerd start TLS inside the filter's tunnel: the filter still sees and judges the name, then passes on encrypted bytes. Every workerd upgrade now needs a build of ours, security releases included. macOS keeps Cloudflare's binary, where such a `connect()` fails. `fetch` over https needs none of this: the filter makes that connection.
- **An Instance behind the filter connects only where workerd does**: the bucket endpoint's port, its peer's, and the TCP API's for an App in `sandbox.apiApps`. That narrows what code that escaped workerd can do around the filter, and doesn't end it: Landlock limits ports, not addresses, and not UDP. With the bucket on 443 such code still reaches any address on 443; only a network namespace would close that.
- **Converting an App, and changing its Primary Worker, interrupt that Worker on the tailnet**: from the Service's withdrawal, or the logout, until the machine has joined and has its certificate. On a test tailnet callers saw 91 s for a conversion and 61 s for a change of Primary Worker, nearly all of it waiting for the certificate. Neither can overlap, since the name can't have two holders. A Commit that fails before the Registry acknowledges it changes nothing; after that, even when the Commit still answers an error, a step that fails is retried, never undone. Turning the setting off takes no machine away.
- **The `tailscaled`s of one data directory share one Let's Encrypt account.** Each would register its own, and Let's Encrypt allows [10 new accounts per IP address every 3 hours](https://letsencrypt.org/docs/rate-limits/), so an Organism with more Apps than that could not convert them or move to another host in one go. organismd makes the key for the shared node and gives it to each machine without one. It is not in the sealed copy, so a new host registers one account.
- **Certificates stay limited.** Let's Encrypt allows 50 per registered domain and 5 per exact set of names every 7 days, across all accounts. `ts.net` is on the Public Suffix List, so each tailnet's name is a registered domain of its own. A converted, renamed or restored machine needs a new certificate.
- Each machine is one more `tailscaled` to run and one more tagged device in the tailnet.

## Proven on a real tailnet

On Linux with `tailscaled` 1.104.6, on a tailnet of its own with no allow-all rule: names, tags and certificates; `dial` to a machine and to an approved Service, whose address shows in status as the filter expects; calls the policy or the filter refuses; conversion and a change of Primary Worker; a tag change that ends with one device of the same name; the same device after a restart, a kill of organismd, and the loss of the machine's local state; a delete without that state; Worker calls through several Rolls without a failure; and one Let's Encrypt account for all machines of a data directory.

## Not proven

Tailscale's own check of the policy `organismctl tailnet policy` prints. Closed ports on a real tailnet, where the policy refused those calls first. A restore on a second host, rather than on the same one with its local state gone. The refusal of Organism's own ports on a real `tailscaled` of the host's own. App machines on macOS. About one in 75 connections that `tailscale nc` opened got no answer, to machines and to ordinary Services alike; the cause is unknown, other clients were not tried, and the filter dials again after a second.
