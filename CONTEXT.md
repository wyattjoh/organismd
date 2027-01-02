# organism

Runs several workerd applications side by side on one host, deployed through Alchemy, so each App gets its own isolated workerd Cluster without hand-managing processes, ports, or bucket layout.

## Language

### The system

**Organism**:
One organismd together with the bucket it owns and every App it runs.
_Avoid_: installation, deployment

**organismd**:
The long-running daemon that supervises Instances and serves the API for organismctl and Alchemy. App requests never pass through it.
_Avoid_: server, agent, controller

**organismctl**:
The command-line client for an organismd.
_Avoid_: CLI (when the specific tool is meant)

**Bucket lease**:
The claim that makes one organismd the sole owner of a bucket.
_Avoid_: bucket lock

### Apps and their parts

**App**:
A named, isolated application that an Organism runs, owning exactly one Cluster and one Prefix.
_Avoid_: project, service, tenant, site

**Cluster**:
workerd's cluster mode as an App uses it: the Instances sharing one Prefix. Each App has exactly one, holding a single Instance except briefly during a Roll.
_Avoid_: Fleet, pool

**Instance**:
One running workerd process of an App's Cluster, started from the App's App Config.
_Avoid_: Node, cell, worker, replica, process

**Copier Instance**:
The stock workerd process that takes a stopped App's place while one class's Durable Objects are copied. It runs on the App's Prefix, Slot and Ceiling from a Config of its own, which holds none of the App's code (ADR 0038). "Copier" for short. An export from Cloudflare uses a copier Worker instead, deployed in the Worker's place.
_Avoid_: exporter, helper, sidecar, maintenance Instance

**Copy mark**:
What an App's Registry record says while the App is stopped for a copy of a class's Durable Objects. An organismd that finds one starts the App only once no Copier Instance can still run (ADR 0038). If an import had begun to write, the App stays stopped until that import is complete or discarded.
_Avoid_: export flag, copy lock, maintenance mode

**Prefix**:
The bucket key prefix holding all of one App's state; its name is the App's name.
_Avoid_: namespace, folder, path

**uniqueKey**:
The permanent string a Durable Object namespace's object IDs and stored data are derived from; a class keeps it through renames and transfers.
_Avoid_: storage key, namespace key, class key

**Registry**:
The Organism's authoritative record of which Apps exist and how they are configured.
_Avoid_: config, catalog, inventory

**Layout**:
The numbered form of an App's stored data in the bucket, recorded in the Registry. organismd runs and writes only an App whose Layout is the one its workerd needs (ADR 0032).
_Avoid_: schema, format version

**Roll**:
Replacing an App's Instance because its Config changed. A Commit Rolls the App onto its new Config, keeping the old Instance live until the replacement is ready unless a class or Worker service rename requires stopping first.
_Avoid_: restart, redeploy, rollout

**Port block**:
The four consecutive loopback ports of `portRange` an App owns, holding the two Slots its Instances run in.
_Avoid_: port range, port pair, allocation

**Address block**:
Four more consecutive ports of `portRange`, which an App owns for every two of its addresses while each address leads to a loopback listener of its own. The App's Registry record lists them (ADR 0035).
_Avoid_: second Port block, listener range

**Slot**:
One half of a Port block, a public and a cluster port, together with the same half of each of the App's address blocks, a port for each of two addresses. A Roll's new Instance takes the Slot its old Instance doesn't hold, and the two peer over their cluster ports while they overlap.
_Avoid_: side, lane, color

**Operator socket**:
The private Unix socket each Instance holds for organismd's D1, KV and R2 operator routes. It never leaves organismd's host, and a Worker cannot reach it.
_Avoid_: operator port, control plane, admin socket

**Sandbox**:
The Landlock domain each Instance runs in, which confines it to its own data directory, its own credentials files, its App's Port block and what every Instance needs. Each Outbound filter runs in one of its own, confined to its socket, the App machine's and outgoing connections.
_Avoid_: jail, container, isolation (for this specifically)

### Code and deployments

**Worker**:
The Workers-style script code an App runs, as authored in an Alchemy stack, and the unit a stack deploys. It deploys under its own script name.
_Avoid_: script, function, service

**Component**:
The Workers of a stack joined by service bindings, in either direction and transitively, which deploy together as one App. A lone Worker is a component of one.
_Avoid_: group, bundle

**Member**:
A Worker of an App. It shares the App's Instance, Prefix and data with the other members, and belongs to exactly one App, which it never leaves for another while deployed.
_Avoid_: Co-hosted Worker, sidecar, dependency

**Root**:
A member no other member binds. A root reconciles after every member it reaches, so a root Commits its App; when an App has several, the roots a deploy reconciles meet and the last to arrive Commits for all.
_Avoid_: entry worker, top-level worker

**Primary Worker**:
The member an App is named after: its single root, or else the root whose logical ID sorts first. Its script is the App's name and the Commit's default script, which gets every request no other Worker's Host names.
_Avoid_: anchor, main worker, entry worker

**Router**:
The `__organism-router` service organismd generates into every App Config; it is no Worker and no staged script. The public socket reaches it first: it routes by Host (an exact public hostname, then a Worker Service label, then the primary Worker), applies the Access gate, enforces `limits.maxRequestBodyBytes` and compresses replies. It does not fan out crons: each Worker's crons come from the App Config.
_Avoid_: gateway, proxy, dispatcher, `organism-router` script

**Artifact**:
A built Worker that has been staged with organismd but is not yet part of any App.
_Avoid_: bundle, build, package, upload

**App Config**:
The workerd Config organismd generates for an App from every member's staged Artifact, its App settings and its bundled services. workerd cannot reload one, so a new App Config is a new Instance.
_Avoid_: deployment, manifest, release

**Version**:
The content hash of an App Config, excluding secret values and the V8 flags that follow the Ceiling. A Commit can Roll onto different assets without changing its Version.
_Avoid_: revision, tag, build number

**Commit**:
Generating an App Config from every member's staged Artifact and making it the one the App serves. The first Commit starts an Instance; later Commits Roll. Only a ready Config whose Registry record is acknowledged replaces the previous one.
_Avoid_: publish, promote, release, apply

**Deploy**:
An entry of an App's deploy history: one acknowledged Commit that changed something, with when it happened and what each member's Artifact became. A Commit that changes nothing is not one, and neither is a settings change or a restart.
_Avoid_: release, revision, rollout, Commit (for the history entry)

**Replacement**:
Alchemy recreating an App under a new name, which gives it a fresh, empty Prefix. An App's name is fixed once deployed, so a stack no longer replaces one.
_Avoid_: redeploy, recreate, migration

### Secrets and configuration

**App secret**:
A secret value passed in a Commit and bound by Worker script and binding name; workerd hands it to the Worker as a native text, JSON or CryptoKey binding in the App Config. organismd encrypts the set, and only the Registry names the accepted one. It carries no App token, broker or env view.
_Avoid_: Commit binding, brokered secret, env overlay, App token

**Daemon config**:
organismd's own configuration file (such as `api`, `budget`, `portRange`, `secrets`, `storageCredentials`, `tailscale`, `public`, `sandbox`, `limits`), read at startup. Retired `celld.*` keys are refused.
_Avoid_: settings, App config

**App settings**:
What an App carries in its Registry record, not in the Worker code: `memoryMb`, `recordRequests`, `protect`, `storageWarnAtMb`, `env` and `owner`, set at creation, by `PATCH` or (but `protect` and `storageWarnAtMb`) by a Commit's `settings`. A change to what an Instance runs under Rolls it.
_Avoid_: daemon config, App Config

**Sealed value**:
A Redacted value in Alchemy State, encrypted with the secrets identity and bound to the stack, stage, State key and field it belongs to, which the State API opens again before answering.
_Avoid_: encrypted state, hidden secret

**Generated entry**:
The module organism builds around a Worker's entry point for console tagging. It keeps the source's exports, and the Worker receives workerd's native `env` and classes unwrapped.

**Storage credentials**:
The bucket key an App's Instance and the Operator socket's routes hold: organismd's own in `shared` mode, or, in `prefix` mode, one issued for the App that reaches only its Prefix, stored encrypted in the App's secrets namespace.
_Avoid_: S3 key, bucket token, IAM user

**Stack lease**:
The claim that lets exactly one Alchemy deploy of a given stack and stage change its state at a time.
_Avoid_: state lock, deploy lock

### Logs

**Console tag**:
The `[organism:<script>] ` prefix a Worker's Entry wrapper puts on each line of its console output, naming the Worker that printed it (ADR 0018).
_Avoid_: log prefix, worker marker

**Instance line**:
A line of an App's logs that no Worker of the App printed: workerd's own output, untagged output, a tag naming no Worker of the App, and organismd's word on the Instance's lifecycle. Every Worker's view of the logs shows them.
_Avoid_: Node line, system log, daemon line

### Instance load

**Ceiling**:
The memory an Instance may use, in MiB: its App's explicit limit or automatic share, which organismd enforces as the Instance's cgroup `memory.max`. An Instance that passes it is OOM-killed and restarted under the crash backoff (ADR 0026).
_Avoid_: quota, cap, memory limit (an App's explicit one only), Pressure, Shedding, Paged cell, Hydration, Epoch GC

### Access

**API token**:
A bearer credential for the Organism's TCP API, minted by organismd and kept only as a hash, with a role: admin (everything), observer (read-only, for the console) or deploy (one Scope). Apps hold none unless their stack gives them one, as the console's does: an observer token it mints and keeps itself.
_Avoid_: App token, deploy key, API key

**Scope**:
What a deploy API token reaches: the Apps one Alchemy stack's listed stages manage, those stages' State and Stack leases, and the capabilities it is allowed beyond deploying.
_Avoid_: permissions, ACL, project

### Tailnet

**Tailnet node**:
The tagged Tailscale device an Organism appears as, run by organismd's own `tailscaled` only while it holds the Bucket lease; its identity lives in the data directory, not the bucket.
_Avoid_: sidecar, Tailscale instance, machine

**App machine**:
The tagged, ephemeral Tailscale device of one App, on an Organism that turns App machines on, run by a `tailscaled` of its own. It is the address of the App's Primary Worker and the source of the App's tailnet calls, and never hosts a Tailscale Service (ADR 0035).
_Avoid_: App node, sidecar, tailnet App

**Outbound filter**:
The sandboxed process of one App that answers its Workers' outbound calls. It refuses tailnet destinations the App did not declare, and makes the allowed ones through the App machine (ADR 0035).
_Avoid_: egress proxy, gateway, firewall

**Client secret**:
The Tailscale OAuth client secret organismd reads from its environment and uses only to mint Auth keys, never handing it to `tailscaled`.
_Avoid_: API key, Tailscale token

**Auth key**:
A single-use, pre-authorized key minted from the Client secret and consumed by one join: the Tailnet node's, when it has no state, with the node's tags, or an App machine's, each time it logs in, as an ephemeral device with its App's tags.
_Avoid_: join token, login key

**Tailscale Service**:
The Tailscale Service of one Worker Service, `svc:<script>`. organismd defines each, serves it from the Tailnet node by proxying directly to the App's one Instance (its public port, or with `tailscale.appMachines` on the Worker's own listener), and advertises it, in that order; the Primary Worker of an App with an App machine has none; its comment is organismd's ownership marker naming the Organism and App, and the Worker Service unless its script is the App's name. Its state, kept in memory only, is `defining`, `awaitingApproval` (not yet in the node's `Self.CapMap["service-host"]`), `serving`, `conflict` (a service of its name without organismd's marker) or `error`. Deleting the App deletes all of them; a clean stop only drains them.
_Avoid_: Service (bare), VIP service, tailnet App, endpoint

**Worker Service**:
A Worker's own name on the network, its script name, as each Cloudflare Worker has its own URL: every Worker has one unless its `workersDev` is off. On an Organism with Tailscale it is a Tailscale Service of its own, or the App machine for the Primary Worker of an App that has one, and on any Organism a Host the App's Router sends to that Worker. Unique across the Organism's App names and Worker Services.
_Avoid_: Worker route, subdomain, alias

**Service name**:
`<script>.<MagicDNS suffix>`, the HTTPS address clients use to reach a Worker through its Tailscale Service.
_Avoid_: tailnet Host, MagicDNS name, Host

**API Service**:
The optional Tailscale Service, named in the Daemon config, that exposes the Organism API over HTTPS. It carries only the API, never App requests.
_Avoid_: control Service, API endpoint

### Public endpoint

**Public endpoint**:
The Cloudflare Tunnel and Pingap proxy organismd runs, only while it holds the Bucket lease, to serve Apps on the public internet.
_Avoid_: ingress, gateway, Funnel

**Public hostname**:
A DNS name, exactly one label under one of the Organism's public domains, at which a Worker is reachable through the Public endpoint, given by its `domain` and its aliases.
_Avoid_: custom domain, public URL, Host

**Route**:
The Public endpoint's mapping of one Public hostname to its App's Instance, which follows the Instance across Rolls and goes away only once a deleted App's Instance has stopped.
_Avoid_: rule, vhost, location
