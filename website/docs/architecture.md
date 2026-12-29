# Architecture

Each app is one workerd process with its own part of an S3 bucket. A daemon, organismd, decides which processes run and with what configuration. Requests go straight to the app's process and never pass through the daemon.

::Diagram{name="request" caption="organismd starts and watches each app, but no request passes through it." text="Tailnet clients reach the app through tailscaled. Public clients reach it through Cloudflare, cloudflared and Pingap. Both arrive at the router inside the app's workerd process, which picks the worker. organismd starts, checks and stops the process, and keeps its lease, registry and artifacts in your S3 bucket. The app keeps its own data in the same bucket."}

## The three programs

- **organismd** is the daemon. It owns the bucket, supervises the workerd processes and serves an HTTP API on a private Unix socket. If you set `api.listen`, it also serves the API over TCP, where every request needs a token.
- **organismctl** is the command-line tool. Run it on the host to inspect apps, create tokens and work with stored data. The daemon is the same program, started with `organismctl daemon`.
- **The Alchemy provider** runs on your laptop or in CI. It builds your workers and sends them to organismd over TCP.

## Apps and workers

| Term | Meaning |
| --- | --- |
| Worker | One script, as you declare it in your stack. |
| App | The unit Organism runs: one worker, or several joined by service bindings. |
| Instance | One running workerd process that serves an app. |
| Prefix | The part of the bucket that holds an app's data. It has the same name as the app. |
| Commit | The step that makes uploaded workers the running version of an app. |

### How workers become apps

You do not declare apps. The provider groups the workers that your service bindings connect. If `shop` binds `cart`, and `blog` stands alone, you get two apps:

- `shop`, containing the workers `shop` and `cart`;
- `blog`, containing one worker.

An app is named after the worker that no other worker binds. If there are several, the one whose logical ID sorts first gives the name.

Workers in one app share a process, a memory limit and stored data, and they deploy together. Workers in different apps share none of these. Binding a KV namespace with the same name from two apps gives you two separate namespaces.

A deployed worker cannot move to another app, because its data would stay behind. The plan refuses a new service binding that would join two deployed apps.

## Storage

Each app is its own workerd cluster, normally with one process. Cluster mode keeps Durable Objects in the bucket, so they outlive the host's disk and can move to a new process during a deploy. It does not make an app highly available, because no second process is waiting to take over.

Cluster mode is an experimental workerd feature. Organism pins one exact release and will not start with another.

The bucket is the source of truth, and files on the host are working copies. Only one organismd may use a bucket at a time. If it loses contact with the bucket for too long, it stops every app. [State and recovery](/docs/state-and-recovery) covers the bucket's contents, this rule and moving hosts.

## The path of a request

1. The request arrives through a [Tailscale Service](/docs/tailscale), a [public hostname](/docs/public-hostnames), or a proxy that you run. All of them forward to the app's port on `127.0.0.1`.
2. A small router inside the workerd process picks the worker. It checks for an exact public hostname, then for a worker name as the first label of the host. Otherwise it uses the app's default worker.
3. The router applies the worker's [access policy](/docs/tailscale#limit-who-can-reach-a-worker), if it has one, and refuses a body over the configured limit.
4. The worker runs. Calls to other workers in the app stay inside the process.

Without Tailscale or a public hostname, an app is reachable only on its loopback port, which can change with each deploy.

The apps still depend on the daemon, which is their parent process. On Linux they stop when it stops or crashes, and return when it starts again. Run it under a service manager such as systemd.

## The path of a deploy

A deploy starts a new process beside the old one and moves traffic once the new one is ready.

::Diagram{name="roll" caption="The old process serves until the new one is ready and recorded." text="After a commit, the new process starts while the old one keeps serving. When the new process is ready, organismd records it with one conditional write to the registry, then moves traffic to it. The old process hands over its objects and stops. If the new process is not ready in time, it is stopped and the old one keeps serving."}

Some changes, such as D1 migrations, stop the old process first. [Deploys](/docs/deploys) has the full sequence and these cases.
