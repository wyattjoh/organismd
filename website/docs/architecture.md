# Architecture

Each app is one workerd process with its own part of an S3 bucket. A daemon, organismd, decides which processes run and with what configuration. Requests go straight to the app's process and never pass through the daemon.

::Diagram{name="request" caption="organismd starts and watches each app, but no request passes through it." text="Tailnet clients reach the app through tailscaled. Public clients reach it through Cloudflare, cloudflared and Pingap. Both arrive at the router inside the app's workerd process, which picks the worker. organismd starts, checks and stops the process, and keeps its lease, registry and artifacts in your S3 bucket. The app keeps its own data in the same bucket."}

## The three programs

**organismd** is the daemon. It owns the bucket, supervises the workerd processes and serves an HTTP API. The API is always available on a private Unix socket. It is also available over TCP if you set `api.listen`, and every TCP request needs a token.

**organismctl** is the command-line tool. Run it on the host to inspect apps, create tokens and work with stored data. It uses the Unix socket. The daemon is the same program, started with `organismctl daemon`.

**The Alchemy provider** runs on your laptop or in CI. It builds your workers and sends them to organismd over the TCP API.

## The vocabulary

| Term | Meaning |
| --- | --- |
| Worker | One script, as you declare it in your stack. |
| App | The unit Organism runs: one worker, or several that call each other through service bindings. |
| Instance | One running workerd process that serves an app. |
| Prefix | The part of the bucket that holds an app's data. It has the same name as the app. |
| Artifact | A built worker that has been uploaded but is not necessarily running. |
| Commit | The step that makes a set of artifacts the running version of an app. |

### How workers become apps

You do not declare apps. The provider looks at the service bindings in your stack and groups the workers that they connect. A worker with no service bindings is an app by itself.

Suppose `shop` binds `cart`, and `blog` stands alone. You get two apps:

- `shop`, containing the workers `shop` and `cart`;
- `blog`, containing one worker.

The first app is named after `shop` because no other worker binds it. If several workers fit that description, the one whose logical ID sorts first gives the app its name.

Workers in one app share a process, a memory limit and stored data, and they deploy together. Workers in different apps share none of these. Binding a KV namespace with the same name from two apps gives you two separate namespaces.

A deployed worker cannot move to another app, because its data would stay behind. If a new service binding would join two deployed apps, the plan is refused.

## One workerd cluster per app

workerd's cluster mode lets several processes share Durable Objects through a bucket. An ownership record in the bucket ensures that one process owns each object at a time, and a new owner restores the object from the bucket.

Organism gives every app a cluster of its own, normally with one process in it. It provides two things:

- **Data outlives the host's disk.** workerd acknowledges a Durable Object write after the bucket holds it.
- **A deploy can overlap.** The new process joins the same cluster, and the old one hands over its objects as it stops.

It does not make an app highly available. No second process is waiting to take over.

Cluster mode is an experimental workerd feature. Organism pins one exact release and will not start with another.

## The bucket is the source of truth

The bucket holds two kinds of data:

- **`_organism/`** holds Organism's own records: the list of apps, uploaded artifacts, Alchemy state, encrypted secrets and hashed API tokens.
- **`<app>/`** holds everything one app stores: Durable Objects, KV, D1, R2, queues and workflows. In `bucketPerApp` mode, this prefix is in a separate bucket for each app.

Files on the host are working copies, so a new host can rebuild every app from the bucket. It also needs things the bucket does not hold: your configuration file, the bucket credentials and the key that decrypts secrets. [State and recovery](/docs/state-and-recovery) has the full list.

Only one organismd may use a bucket at a time. It holds a lease, a record that it renews every 10 seconds by default. If it cannot renew the lease in time, or another daemon takes it, it kills every app process at once. This prevents two hosts from running the same apps against the same data. The cost is that a long bucket outage stops your apps.

## The path of a request

1. The request arrives through a Tailscale Service, a public hostname, or a proxy that you run. All of them forward to the app's port on `127.0.0.1`.
2. Inside the workerd process, a small router that Organism generates picks the worker. It checks for an exact public hostname, then for a worker name as the first label of the host. Otherwise it uses the app's default worker.
3. The router applies the worker's [access policy](/docs/tailscale#limit-who-can-reach-a-worker), if it has one, and refuses a body over the configured limit.
4. The worker runs. Calls to other workers in the app stay inside the process.

Tailscale and public hostnames are optional. Without either, an app is reachable only on its loopback port, and that port can change with each deploy.

### Why the daemon stays out of the way

organismd holds no app connections. A slow API call or a stuck deploy therefore does not sit between a client and an app, and WebSockets do not depend on a proxy inside the daemon.

This does not mean that apps survive without the daemon. organismd is their parent process. When you stop it cleanly, it lets each app finish and then stops it. If it crashes on Linux, the kernel kills the apps too. They return when organismd starts again, so run it under a service manager such as systemd.

## The path of a deploy

::Diagram{name="roll" caption="The old process serves until the new one is ready and recorded." text="After a commit, the new process starts while the old one keeps serving. When the new process is ready, organismd records it with one conditional write to the registry, then moves traffic to it. The old process hands over its objects and stops. If the new process is not ready in time, it is stopped and the old one keeps serving."}

1. `alchemy deploy` takes a lease on the stack and stage, so two deploys of the same stage cannot interleave.
2. The provider builds each changed worker and uploads it as an artifact. An artifact is named by the hash of its content. Running apps have not changed yet.
3. The provider commits the app, sending the full list of its workers in one request.
4. organismd generates one workerd configuration for the whole app and starts a new process beside the old one, on a different port.
5. When the new process reports that it is ready, organismd writes the app's record to the bucket. **That write is the moment the deploy takes effect.**
6. organismd points Tailscale and public hostnames at the new port, then asks the old process to stop. The old process hands over its Durable Objects and exits.

If the new process is not ready within `rollTimeoutSeconds` (120 by default), organismd stops it and the old one keeps serving.

Two kinds of deploy do not overlap fully, so expect a short interruption:

- **D1 migrations.** The old process stops before the migrations run. If they fail, organismd starts the previous version again. Migrations that already succeeded are not undone.
- **Some Durable Object class changes.** The old process stops first when a class is renamed or moved between workers, or when one deploy both adds and removes workers.

[Deploys](/docs/deploys) covers these cases, and what clients see during a switch.

## Choices and their costs

| Choice | What you gain | What it costs |
| --- | --- | --- |
| One process per app | A crash, memory limit or sandbox applies to one app. | Each app carries the memory of its own runtime. |
| One process for the workers in an app | Fast calls and deploys that change together. | Those workers are not isolated from each other. |
| A new process for every deploy | A version that does not start never receives traffic. | Memory use rises briefly while two processes run. |

[Security](/docs/security) explains what the process boundary protects, and [Guarantees](/docs/guarantees) explains what happens when each part fails.
