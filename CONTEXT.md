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

**uniqueKey**:
The permanent string a Durable Object namespace's object IDs and stored data are derived from; a class keeps it through renames and transfers.
_Avoid_: storage key, namespace key, class key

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
The Workers-style script code an App runs, as authored in an Alchemy stack, and the unit a stack deploys. It deploys under its own script name.
_Avoid_: script, function, service

**Component**:
The Workers of a stack joined by service bindings, in either direction and transitively, which deploy together as one App. A lone Worker is a component of one.
_Avoid_: group, cluster, bundle

**Member**:
A Worker of an App. It shares the App's Node, Prefix and data with the other members, and belongs to exactly one App, which it never leaves for another while deployed.
_Avoid_: Co-hosted Worker, sidecar, dependency

**Root**:
A member no other member binds. A root reconciles after every member it reaches, so a root Commits its App; when an App has several, the roots a deploy reconciles meet and the last to arrive Commits for all.
_Avoid_: entry worker, top-level worker

**Anchor Worker**:
The member an App is named after: its single root, or else the root whose logical ID sorts first. Its script is the App's name and the Commit's default script, which gets every request no other Worker's Host names; in a single-Worker App celld fires its crons, and in a routed App the Router does.
_Avoid_: Primary Worker, main worker, entry worker

**Router**:
The Worker the Alchemy provider generates for an App with more than one Worker, deployed last under the reserved script `organism-router` so celld's Fleet-wide selector ends on it. It sends each request whose Host names a Worker Service to that Service's Worker, and every other request to the anchor Worker. It declares every Worker's crons, which celld fires only for the script it serves, and runs each on every Worker declaring it through the reserved scheduled entrypoint of that Worker's Entry wrapper.
_Avoid_: gateway, proxy, dispatcher

**Artifact**:
A built Worker that has been staged with organismd but is not yet part of any App.
_Avoid_: bundle, build, package, upload

**Deployment**:
celld's immutable, versioned copy of an App's Workers inside its Prefix.
_Avoid_: release, rollout, publish

**Version**:
The content-derived identifier of one Deployment, as celld derives it from the Worker deployed last alone: the Router, else the anchor Worker. A Commit that changes only another member, such as a callee, keeps the App's Version, since each Node reports, and organismd converges on and adopts, that last Worker's.
_Avoid_: revision, tag, build number

**Commit**:
Turning every member's Artifact into a new Deployment of an App, each under its own script with its own exposure, and making it the one the App serves. A Commit cut short between its first and last deploy is rolled back to the App's last good one before any Node of the App may start.
_Avoid_: publish, promote, release, apply

**Replacement**:
Alchemy recreating an App under a new name, which gives it a fresh, empty Prefix. An App's name is fixed once deployed, so a stack no longer replaces one.
_Avoid_: redeploy, recreate, migration

### Secrets and configuration

**Brokered secret**:
A secret value that organismd holds for an App and hands to its Workers at runtime instead of writing it into a Deployment.
_Avoid_: env secret, secret var, vault secret

**Sealed value**:
A Redacted value in Alchemy State, encrypted with the secrets identity and bound to the stack, stage, State key and field it belongs to, which the State API opens again before answering.
_Avoid_: encrypted state, hidden secret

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

### Logs

**Console tag**:
The `[organism:<script>] ` prefix a Worker's Entry wrapper puts on each line of its console output, naming the Worker that printed it (ADR 0018).
_Avoid_: log prefix, worker marker

**Node line**:
A line of an App's logs that no Worker of the App printed: celld's own output, untagged output, a tag naming no Worker of the App, and organismd's word on the Node's lifecycle. Every Worker's view of the logs shows them.
_Avoid_: system log, daemon line

### Node load

**Ceiling**:
The memory a Node may use, in MiB: its App's explicit limit or automatic share, which organismd hands celld as `CELLD_MAX_RSS_MB` and against which celld weighs the Node's in-use memory.
_Avoid_: quota, cap, memory limit (an App's explicit one only)

**Pressure**:
celld's verdict, from its latest load sample, that a Node's memory has passed a watermark below its Ceiling.
_Avoid_: overload, OOM

**Shedding**:
celld releasing a pressured Node's coldest cells, giving its reason while it lasts, to bring the Node back under its Ceiling.
_Avoid_: eviction (for this specifically), throttling

**Paged cell**:
A cell, celld's database for one Durable Object, that a Node restored paged: it serves at once from a sparse local file and reads each page from the bucket on first use instead of downloading its whole cut first.
_Avoid_: D1 cell, lazy restore

**Hydration**:
celld's background fill of a Paged cell's remaining pages at the Node's `CELLD_LTX_HYDRATE_MBPS`, one cell at a time per Node, until it holds its whole cut. organismd reads it from celld's lines as hydrating, complete, disabled, stopped or closed.
_Avoid_: D1 hydration, warm-up, sync

**Epoch GC**:
celld's deletion of a cell's superseded epoch prefixes, the ones no restore reads, by the cell's owner once they are older than the Node's `CELLD_LTX_RETENTION_SECS`; organismd sets it from `celld.ltxRetentionSeconds` for every App whose Node environment doesn't. Off unless set.
_Avoid_: compaction, retention policy, pruning

### Access

**API token**:
A bearer credential for the Organism's TCP API, minted by organismd and kept only as a hash, with a role: admin (everything), observer (read-only, for the console) or deploy (one Scope).
_Avoid_: App token, deploy key, API key

**Scope**:
What a deploy API token reaches: the Apps one Alchemy stack's listed stages manage, those stages' State and Stack leases, and the capabilities it is allowed beyond deploying.
_Avoid_: permissions, ACL, project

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
The Tailscale Service of one Worker Service, `svc:<script>`. organismd defines each, serves it from the Tailnet node by proxying directly to the App's one Node, and advertises it, in that order; its comment is organismd's ownership marker naming the Organism and App, and the Worker Service unless its script is the App's name. Its state, kept in memory only, is `defining`, `awaitingApproval` (not yet in the node's `Self.CapMap["service-host"]`), `serving`, `conflict` (a service of its name without organismd's marker) or `error`. Deleting the App deletes all of them; a clean stop only drains them.
_Avoid_: VIP service, tailnet App, endpoint

**Worker Service**:
A Worker's own name on the network, its script name, as each Cloudflare Worker has its own URL: every Worker has one unless its `workersDev` is off. It is a Service of its own on an Organism with Tailscale, and on any Organism a Host the App's Router sends to that Worker. Unique across the Organism's App names and Worker Services.
_Avoid_: Worker route, subdomain, alias

**Service name**:
`<script>.<MagicDNS suffix>`, the HTTPS address clients use to reach a Worker through its Service.
_Avoid_: tailnet Host, MagicDNS name, Host

**API Service**:
The optional Tailscale Service, named in organismd's configuration, that exposes the Organism API over HTTPS. It carries only the API, never App requests.
_Avoid_: control Service, API endpoint

### Public endpoint

**Public endpoint**:
The Cloudflare Tunnel and Pingap proxy organismd runs, only while it holds the Bucket lease, to serve Apps on the public internet.
_Avoid_: ingress, gateway, Funnel

**Public hostname**:
A DNS name, exactly one label under one of the Organism's public domains, at which a Worker is reachable through the Public endpoint, given by its `domain` and its aliases.
_Avoid_: custom domain, public URL, Host

**Route**:
The Public endpoint's mapping of one Public hostname to its App's Node, which follows the Node across Rolls and goes away only once a deleted App's Node has stopped.
_Avoid_: rule, vhost, location
