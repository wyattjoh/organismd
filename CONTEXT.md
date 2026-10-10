# organism

Runs several celld applications side by side on one host, deployed through Alchemy, so each app gets its own isolated celld fleet without hand-managing processes, ports, or bucket layout.

## Language

### The system

**Organism**:
One organismd together with the bucket it owns and every App it runs.
_Avoid_: cluster, instance, installation

**organismd**:
The long-running daemon that supervises Nodes and serves the API for organismctl and Alchemy. App requests never pass through it.
_Avoid_: server, agent, controller

**organismctl**:
The command-line client for an organismd.
_Avoid_: CLI (when the specific tool is meant)

**Bucket lease**:
The claim that makes one organismd the sole owner of a bucket.
_Avoid_: bucket lock

### Apps and their parts

**App**:
A named, isolated application that an Organism runs, owning exactly one Fleet, one Prefix, and one Node.
_Avoid_: project, service, tenant, site

**Fleet**:
celld's term for every Node sharing one Prefix; in an Organism each App has exactly one, holding a single Node except briefly during a Roll.
_Avoid_: cluster, pool

**Node**:
One running celld process belonging to an App's Fleet.
_Avoid_: instance, worker, replica, process

**Prefix**:
The bucket key prefix holding all of one App's state; its name is the App's name.
_Avoid_: namespace, folder, path

**Registry**:
The Organism's authoritative record of which Apps exist and how they are configured.
_Avoid_: config, catalog, inventory

**Roll**:
Replacing an App's Node with a new one because the App's configuration changed, keeping the old Node serving until the new one is healthy. A Commit changes what a Node serves without a Roll.
_Avoid_: restart, redeploy, rollout

**Port block**:
The four loopback ports an App owns, holding the two Slots its Nodes run in.
_Avoid_: port range, port pair, allocation

**Slot**:
One half of a Port block, a public and an operator port; a Roll's new Node takes the Slot its old Node doesn't hold.
_Avoid_: side, lane, color

**Sandbox**:
The Landlock domain each Node runs in, which confines it to its own data directory, its App's Port block and what every Node needs.
_Avoid_: jail, container, isolation (for this specifically)

### Code and deployments

**Worker**:
The Workers-style script code an App runs, as authored in an Alchemy stack.
_Avoid_: script, function, service

**Primary Worker**:
The one Worker an App serves publicly and whose crons fire. A Commit deploys it last, under the App's name, so celld's Fleet-wide selector ends on it.
_Avoid_: main worker, entry worker

**Co-hosted Worker**:
A Worker committed into an App alongside its Primary Worker because the Primary Worker binds it through a service binding, directly or through other Co-hosted Workers. It shares the App's Node, Prefix and data, deploys under its own name before the Primary Worker, and is reached only through service bindings, not served publicly; its crons don't fire yet, so they are refused. One Worker belongs to one App.
_Avoid_: sidecar, secondary worker, dependency

**Artifact**:
A built Worker that has been staged with organismd but is not yet part of any App.
_Avoid_: bundle, build, package, upload

**Deployment**:
celld's immutable, versioned copy of an App's Workers inside its Prefix.
_Avoid_: release, rollout, publish

**Version**:
The content-derived identifier of one Deployment, as celld derives it from the Primary Worker alone. A Commit that changes only a Co-hosted Worker keeps the App's Version, since each Node reports, and organismd converges on and adopts, the Primary Worker's.
_Avoid_: revision, tag, build number

**Commit**:
Turning Artifacts into a new Deployment of an App and making it the one the App serves. A Commit cut short between its first and last deploy is rolled back to the App's last good one before any Node of the App may start.
_Avoid_: publish, promote, release, apply

**Replacement**:
Alchemy recreating an App under a new name, which gives it a fresh, empty Prefix.
_Avoid_: redeploy, recreate, migration

### Secrets and configuration

**Brokered secret**:
A secret value that organismd holds for an App and hands to its Workers at runtime instead of writing it into a Deployment.
_Avoid_: env secret, secret var, vault secret

**App token**:
The revocable credential a Worker presents to organismd to fetch its App's Brokered secrets.
_Avoid_: API key, secret token

**Entry wrapper**:
The code organism places around a Worker's entry point so Brokered secrets and structured values appear in the Worker's environment.
_Avoid_: shim, polyfill, middleware, loader

**Stack lease**:
The claim that lets exactly one Alchemy deploy of a given stack and stage change its state at a time.
_Avoid_: state lock, deploy lock

### Tailnet

**Tailnet node**:
The tagged Tailscale device an Organism appears as, run by organismd's own `tailscaled` only while it holds the Bucket lease; its identity lives in the data directory, not the bucket.
_Avoid_: sidecar, Tailscale instance, machine

**Client secret**:
The Tailscale OAuth client secret organismd reads from its environment and uses only to mint Auth keys, never handing it to `tailscaled`.
_Avoid_: API key, Tailscale token

**Auth key**:
A single-use, pre-authorized key carrying the node's tags, minted from the Client secret when the Tailnet node has no state, and consumed by that one join.
_Avoid_: join token, login key

**Service**:
An App's Tailscale Service, `svc:<app name>`, which organismd defines, serves from the Tailnet node by proxying directly to the App's Node, and advertises, in that order; its comment is organismd's ownership marker naming the Organism and App. Its state, kept in memory only, is `defining`, `awaitingApproval` (not yet in the node's `Self.CapMap["service-host"]`), `serving`, `conflict` (a service of its name without organismd's marker) or `error`. Deleting the App deletes the Service with it; a clean stop only drains it.
_Avoid_: VIP service, tailnet App, endpoint

**Service name**:
`<app name>.<MagicDNS suffix>`, the HTTPS address clients use to reach an App through its Service. A Replacement gets a new one.
_Avoid_: tailnet Host, MagicDNS name, Host

**API Service**:
The optional Tailscale Service, named in organismd's configuration, that exposes the Organism API over HTTPS. It carries only the API, never App requests.
_Avoid_: control Service, API endpoint

### Public endpoint

**Public endpoint**:
The Cloudflare Tunnel and Pingap proxy organismd runs, only while it holds the Bucket lease, to serve Apps on the public internet.
_Avoid_: ingress, gateway, Funnel

**Public hostname**:
The DNS name under one of the Organism's public domains at which an App that opts in is reachable through the Public endpoint, by default `<app name>.<first domain>`.
_Avoid_: custom domain, public URL, Host

**Route**:
The Public endpoint's mapping of one App's Public hostname to its Node, which follows the Node across Rolls and goes away only once a deleted App's Node has stopped.
_Avoid_: rule, vhost, location
