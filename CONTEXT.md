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
The Worker an App names as its own, which gets every request no Worker Service claims. A Commit deploys it after its Co-hosted Workers, under the App's name, and last unless the App has a Router; in a single-Worker App celld fires its crons, and in a routed App the Router does.
_Avoid_: main worker, entry worker

**Co-hosted Worker**:
A Worker committed into an App alongside its Primary Worker because the Primary Worker binds it through a service binding, directly or through other Co-hosted Workers. It shares the App's Node, Prefix and data, deploys under its own name before the Primary Worker, and is reached through service bindings, or through a Worker Service of its own. One Worker belongs to one App.
_Avoid_: sidecar, secondary worker, dependency

**Router**:
The Worker the Alchemy provider generates for an App with more than one Worker, deployed last under the reserved script `organism-router` so celld's Fleet-wide selector ends on it. It sends each request whose Host names a Worker Service to that Service's Worker, and every other request to the Primary Worker. It declares every Worker's crons, which celld fires only for the script it serves, and runs each on every Worker declaring it through the reserved scheduled entrypoint of that Worker's Entry wrapper.
_Avoid_: gateway, proxy, dispatcher

**Artifact**:
A built Worker that has been staged with organismd but is not yet part of any App.
_Avoid_: bundle, build, package, upload

**Deployment**:
celld's immutable, versioned copy of an App's Workers inside its Prefix.
_Avoid_: release, rollout, publish

**Version**:
The content-derived identifier of one Deployment, as celld derives it from the Worker deployed last alone: the Router, else the Primary Worker. A Commit that changes only another Worker keeps the App's Version, since each Node reports, and organismd converges on and adopts, that last Worker's.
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

**Storage credentials**:
The bucket key an App's Node, `celld deploy` and operator commands hold: organismd's own in `shared` mode, or, in `prefix` mode, one issued for the App that reaches only its Prefix, stored encrypted beside its Brokered secrets.
_Avoid_: S3 key, bucket token, IAM user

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
One of an App's Tailscale Services: its own, `svc:<app name>`, and one per Worker Service, `svc:<worker service name>`. organismd defines each, serves it from the Tailnet node by proxying directly to the App's one Node, and advertises it, in that order; its comment is organismd's ownership marker naming the Organism and App, and the Worker Service for one. Its state, kept in memory only, is `defining`, `awaitingApproval` (not yet in the node's `Self.CapMap["service-host"]`), `serving`, `conflict` (a service of its name without organismd's marker) or `error`. Deleting the App deletes all of them; a clean stop only drains them.
_Avoid_: VIP service, tailnet App, endpoint

**Worker Service**:
A name an App gives one of its Workers, as each Cloudflare Worker has its own URL: a Service of its own on an Organism with Tailscale, and on any Organism a Host the App's Router sends to that Worker. Unique across the Organism's App names and Worker Services.
_Avoid_: Worker route, subdomain, alias

**Service name**:
`<app name>.<MagicDNS suffix>`, or `<worker service name>.<MagicDNS suffix>`, the HTTPS address clients use to reach an App, or one of its Workers, through its Service. A Replacement gets a new one for the App's own.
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
