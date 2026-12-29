# What Organism is

Organism runs many Cloudflare Workers apps side by side on one Linux host you own. You write apps for the Workers platform and deploy them with [Alchemy](https://alchemy.run). Organism turns each one into its own [workerd](https://github.com/cloudflare/workerd) process, keeps that process running, and stores the app's data in an S3 bucket you control.

workerd is the open-source JavaScript and WebAssembly runtime based on the code that powers Cloudflare Workers. Organism runs the official release and does not patch or reimplement the runtime. It supplies the platform around it.

::Diagram{name="request" caption="organismd starts and watches each app, but no request passes through it." text="Tailnet clients reach the app through tailscaled. Public clients reach it through Cloudflare, cloudflared and Pingap. Both arrive at the router inside the app's workerd process, which picks the worker. organismd starts, checks and stops the process, and keeps its lease, registry and artifacts in your S3 bucket. The app keeps its own data in the same bucket."}

## The problem

workerd is a server runtime, not a hosting platform. You give it a configuration, and it serves the workers in that configuration until the process ends. Most of what happens around that process is left to you:

- Something has to start workerd, notice when it crashes, and start it again.
- workerd reads its configuration only at startup, so every change needs a new process and a plan for moving traffic to it.
- Workers in one process share one set of operating system permissions. workerd's own documentation warns that it is not a hardened sandbox.
- The open-source runtime does not enforce CPU or memory limits.
- Bindings need services behind them. Recent releases bundle KV, D1, Queues, Cron Triggers and Workflows, but you have to wire each one up. The R2 binding only forwards HTTP requests to a service that you provide.

workerd also has an experimental cluster mode, which stores Durable Objects in a bucket, and a `workerd deploy` command that publishes to that bucket. Organism builds on cluster mode. It does not use `workerd deploy`, because a running workerd process only picks up a published deployment when it restarts, and something still has to manage that restart.

## What Organism adds

Organism has three parts:

- **organismd**, a daemon that runs on the host. It starts, replaces and restarts workerd processes, and keeps the record of every app.
- **organismctl**, a command-line tool for the person who runs the host.
- **An Alchemy provider**, which lets a stack written with Alchemy's Cloudflare resources deploy to your host.

For a supported stack, moving from Cloudflare means changing the providers and the state store:

```ts
import * as Organism from "@wyattjoh/organism-alchemy";

export default Alchemy.Stack(
  "Shop",
  { providers: Organism.providers(), state: Organism.state() },
  // The same Cloudflare.Worker, KV, D1 and R2 resources as before.
  program,
);
```

The provider refuses features it cannot deploy, usually while planning. A few settings that only tune Cloudflare's own network are ignored with a warning. See [Compatibility](/docs/compatibility).

## workerd alone and with Organism

| Concern | workerd alone | With Organism |
| --- | --- | --- |
| Running processes | One process serves one configuration. You supply a supervisor. | One process per app, restarted after a crash with a delay that grows from 1 second to 1 minute. |
| Deploying | Restart to load a new configuration. The experimental `workerd deploy` publishes to a bucket, and processes read it at startup. | A deploy starts a new process, waits until it is ready, then moves traffic. If it never becomes ready, the previous version stays in service or is started again. |
| Durable data | Durable Objects can live in memory, on local disk or, in experimental cluster mode, in a bucket. | Always cluster mode, with a separate bucket prefix for each app. |
| KV, D1, Queues, Cron, Workflows | Bundled as experimental modules that you configure. | Configured for you from the resources in your stack. |
| R2 | A binding that needs a backing service. | A backing service that stores objects under the app's prefix. |
| D1 migrations | Not applied for you. | Applied during the deploy. |
| Isolation between apps | Workers in a process are separated by the runtime only. | A separate process and, by default, a separate Linux Landlock sandbox for each app. |
| Memory limits | None enforced. | A hard limit for each app through Linux cgroups, on by default. |
| Secrets | Values in the configuration or the environment. | Encrypted in the bucket and passed to the worker as ordinary bindings. |
| Networking | Listens on the sockets you configure. | A loopback port for each app, with optional Tailscale and public hostnames. |
| Moving to a new host | Up to you. | Start organismd with the same bucket, configuration and keys. It restores every app. |

Organism cannot remove workerd's limits. Cluster mode is experimental upstream, so Organism requires one exact workerd release and refuses to start with any other.

## What you give up

- **There is one host.** Each app has one running process, except briefly during a deploy. If the host stops, your apps stop until you start organismd there or elsewhere.
- **The daemon matters.** Requests do not pass through organismd, but on Linux its apps stop when it stops. See [Architecture](/docs/architecture).
- **The bucket matters.** Durable writes wait for the bucket, so its latency becomes your write latency. If organismd cannot renew its claim on the bucket for about 25 seconds, with the default settings, it stops every app.
- **Some features are missing.** Containers are not supported, and `console` output from workers is not captured yet. See [Limitations](/docs/limitations).

## Who it is for

Organism suits you if:

- you have a homelab or a single server, and several small apps to run on it;
- you like the Workers programming model, especially Durable Objects, and want the data in your own bucket;
- you want private apps on your tailnet, or a few public ones, without a container platform;
- you can accept a short outage when the host restarts.

Use Cloudflare instead if:

- you need your app to keep running when a machine fails;
- you need requests served near users around the world, or capacity beyond one host;
- you run code from people you do not trust. Organism narrows what an app can reach, but it is not designed as a public multi-tenant platform;
- you depend on products outside the [supported set](/docs/compatibility);
- you do not want to look after a Linux host, a bucket and their backups.

Your apps stay ordinary Workers code, so the choice is not permanent. Your data does not move by itself in either direction.

## Where to go next

- [Architecture](/docs/architecture) explains the parts and how a request and a deploy move through them.
- [Quick start](/docs/quick-start) takes you from an empty host to a running app.
- [Guarantees](/docs/guarantees) states what you can rely on when something fails.
- [Security](/docs/security) describes the boundaries between apps, and where they end.
