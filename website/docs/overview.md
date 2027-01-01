# What Organism is

Organism runs many Cloudflare Workers apps side by side on one Linux host you own. You deploy them with [Alchemy](https://alchemy.run). Organism runs each app in its own [workerd](https://github.com/cloudflare/workerd) process, keeps that process running, and stores the app's data in an S3 bucket you control.

::Diagram{name="request" caption="organismd starts and watches each app, but no request passes through it." text="Tailnet clients reach the app through tailscaled. Public clients reach it through Cloudflare, cloudflared and Pingap. Both arrive at the router inside the app's workerd process, which picks the worker. organismd starts, checks and stops the process, and keeps its lease, registry and artifacts in your S3 bucket. The app keeps its own data in the same bucket."}

workerd is the open-source runtime based on the code that powers Cloudflare Workers. Organism runs a pinned release, on Linux with one small patch that lets `connect()` use TLS when an app has its own tailnet machine, and supplies the platform around it:

- **organismd**, a daemon on the host that starts, replaces and restarts workerd processes.
- **organismctl**, a command-line tool for the person who runs the host.
- **An Alchemy provider**, which deploys a stack written with Alchemy's Cloudflare resources to your host.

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

The provider refuses features it cannot deploy, usually while planning. It ignores some Cloudflare-only settings, not always with a warning. See [Compatibility](/docs/compatibility).

## workerd alone and with Organism

| Concern | workerd alone | With Organism |
| --- | --- | --- |
| Processes | You supply a supervisor. | One process per app, restarted after a crash. |
| Deploying | Restart to load a new configuration. | The new process must be ready before it takes traffic. If it fails, the previous version serves. |
| Durable Objects | In memory, on disk or, in experimental cluster mode, in a bucket. | Always in your bucket, under a separate prefix for each app. |
| KV, D1, Queues, Cron, Workflows | Experimental modules that you configure. | Configured from your stack. D1 migrations run during the deploy. |
| R2 | A binding that needs a backing service. | The service is included. |
| Isolation | Workers in a process are separated by the runtime only. | A process and, by default, a Linux Landlock sandbox for each app. |
| Memory limits | None. | A hard limit for each app, on by default. |
| Secrets | Values in the configuration or environment. | Encrypted in the bucket. |
| Networking | The sockets you configure. | A loopback port for each app, with optional Tailscale and public hostnames. |
| Moving hosts | Up to you. | Start organismd with the same bucket, configuration and keys. |

Cluster mode is experimental upstream, so Organism requires one exact workerd release and refuses to start with any other.

## What you give up

- **There is one host.** If it stops, your apps stop until you start organismd there or elsewhere.
- **The daemon matters.** On Linux, the apps stop when organismd stops.
- **The bucket matters.** Durable writes wait for it, and a [long bucket outage](/docs/state-and-recovery) stops every app.
- **Some features are missing.** For example, containers are not supported, and `console` output from workers is not captured yet.

Organism is not designed to run code from people you do not trust. [Limitations](/docs/limitations) helps you decide whether it suits you.

To try it, follow the [quick start](/docs/quick-start).
