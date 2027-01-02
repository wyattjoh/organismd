# Durable Objects

Durable Objects work on Organism with SQLite storage, alarms, RPC and WebSockets. All objects of an app run in its one process, and share its thread and memory limit.

## Declare a class

```ts
const api = yield* Cloudflare.Worker("Api", {
  main: "./src/api.ts",
  compatibility: { date: "2026-09-01" },
  env: { COUNTER: Cloudflare.DurableObject("Counter") },
});
```

```ts
// src/api.ts
import { DurableObject } from "cloudflare:workers";

export class Counter extends DurableObject {
  async increment() {
    const next = ((await this.ctx.storage.get<number>("count")) ?? 0) + 1;
    await this.ctx.storage.put("count", next);
    return next;
  }
}

export default {
  async fetch(request: Request, env: any) {
    return new Response(String(await env.COUNTER.getByName("home").increment()));
  },
};
```

Every class uses SQLite storage, and new classes need no migrations.

## Storage

A write is acknowledged only once the bucket has it, so it [survives the loss of the host](/docs/guarantees), and write speed depends on how close the bucket is.

An idle object leaves memory after about ten seconds. Keep important state in storage, not only in class fields.

Deleting the app deletes its objects.

## Order of calls

Await each call when order matters. Calls sent to an object without awaiting the one before can arrive in any order while the object is starting.

## Deploys and crashes

On a deploy, the old process hands its objects to the new one:

- An RPC call can fail once with a retryable error. Retry it when that is safe.
- A request already running in an object has about one second to finish, and is then cancelled. It may have done part of its work, so make important operations safe to repeat.

After a crash there is no handover. Requests to objects that were in use can fail or wait for up to 20 seconds.

## Alarms

Alarms run at least once and survive restarts, so write handlers that can safely run twice. If a handler throws, workerd retries it up to six times, with a growing delay that starts at two seconds. An alarm that falls due while Organism is stopped runs after it starts again.

<!-- agents -->
Organism's test suite does not yet exercise a user-defined alarm directly, though queues, cron triggers and workflows all depend on them.
<!-- /agents -->

## WebSockets

Organism's tests do not cover the hibernation API (`ctx.acceptWebSocket()`).

**Every deploy or restart of the app closes its WebSockets**, even if the deploy changes only another worker in the same app. Hibernation does not prevent this. Clients must reconnect and restore their session from storage.

## Rename a class

Change the class name in code, and tell the stack the old name:

```ts
env: { TALLY: Cloudflare.DurableObject("Tally", { renamedFrom: "Counter" }) },
```

IDs and stored data stay the same.<!-- agents --> If you keep the binding name and change only `className`, you do not need `renamedFrom`:

```ts
env: { COUNTER: Cloudflare.DurableObject("Counter", { className: "Tally" }) },
```<!-- /agents -->

<!-- agents -->
You can leave `renamedFrom` in place after the deploy. If you remove it and later add it back, the deploy is refused.
<!-- /agents -->

## Move a class to another worker

Declare the class on its new host, name the old host, and remove the class from the old host **in the same deploy**:

```ts
const old = yield* Cloudflare.Worker("OldHost", {
  main: "./src/old.ts", // no longer exports or binds Counter
});

const api = yield* Cloudflare.Worker("Api", {
  main: "./src/api.ts", // now exports Counter
  env: {
    OLD: old,
    COUNTER: Cloudflare.DurableObject("Counter", { transferredFrom: "OldHost" }),
  },
});
```

- Both workers must already belong to the same app.
- A class cannot be renamed and moved in one step.
<!-- agents -->
- If you list several former hosts, exactly one must match.
- `transferredFrom` is refused on a fresh stage. Add it only to stages that hold the data.
<!-- /agents -->

Renames and moves [stop the old process first](/docs/deploys), so expect a short interruption.

## Remove a class

Removing a class from the stack does **not delete its data**, unlike on Cloudflare. If you add the class again under the same name and worker, it serves the same objects.

No command deletes one retired class. To reclaim the space, call `ctx.storage.deleteAll()` in the objects before you remove the class, or delete the whole app.

## Move objects from Cloudflare

`organismctl cloudflare export` copies the objects of one class from a Worker on Cloudflare to a file, which [`do import`](/docs/cli#do) writes into a class on Organism. It needs no Organism to export.

> **The whole Worker is down while it copies**, not only the class. Every route and class of it answers `503`, its crons are missed, and mail to an Email Worker fails.

> **Nobody may upload or deploy to the Worker while an export runs**, CI included. Cloudflare has no lock for this, so another deployment can be replaced.

Cloudflare can't run this kind of copy beside your code, so the command deploys a copier in the Worker's place, and afterwards deploys your own versions again. It also uploads your latest version again, without deploying it, so that the copier is never the latest one.

**Anything written after the export is lost.** The Worker runs again when the export ends, so stop writes first. Rehearse with an earlier export before the real move. Not all of it has been tried on Cloudflare (see [what hasn't been tried](#what-hasnt-been-tried)), so try it on a copy of your Worker first.

1. Deploy the app to Organism with the class.
2. Collect the objects' names, one on each line, in a file such as `names.txt`. Only names you give are copied, and Cloudflare can't list them: take them from your own data, such as user or room IDs.
3. Stop writes on both sides, for example with a maintenance mode in your Worker. Then pause everything that uploads or deploys the Worker, such as CI, until the export has ended.
4. Pause the delivery of the Worker's queues, or their messages use up their retries while it is down:

   ```sh
   npx wrangler queues pause-delivery <queue>
   ```

5. Create an API token with **Workers Scripts: Edit**, and export:

   ```sh
   export CLOUDFLARE_API_TOKEN=... CLOUDFLARE_ACCOUNT_ID=...
   organismctl cloudflare export my-worker Room --names names.txt --out rooms.ndjson
   ```

   It asks you to type the Worker's name before it takes the Worker down. Each class needs its own export, and its own outage.
6. Read the report. Names whose objects hold nothing must come out of the names file, or the import is refused. It also counts objects with data that no name was given for: **those are not in the file**. If no name holds data, the export fails and writes no file.
7. Check the file, then import it. A file from Cloudflare always needs `--names`:

   ```sh
   organismctl do shop import Room rooms.ndjson --names names.txt --check
   organismctl do shop import Room rooms.ndjson --names names.txt
   ```

8. Check your data, send your traffic to the app and allow writes again. Resume the queues if the Worker on Cloudflare still needs them.

Keep the Worker and the file until you are sure. **The file holds the objects' data unencrypted.**

If the command is killed or can't restore the Worker, it has printed a `curl` command that does. That replaces whatever is live, so first [look at what is live](/docs/cli#cloudflare-export), and decide yourself before you replace somebody else's deployment. Then check the Worker. If it prints **NEXT STEP**, deploy the Worker from its own source (for example `npx wrangler deploy`) before anything else.

A command killed with SIGKILL also leaves a partial file named `.tmp` and six random characters in the folder of `--out`. **It holds objects' data unencrypted**: delete it.

<!-- agents -->
The Worker needs a `workers.dev` URL, or pass `--url` with one whose host sends every path to it, without a login in front. A `--url` with a path, query or fragment is refused. The account also comes from `--account`. Without a terminal the command refuses unless you pass `--yes`. It warns that running Workflows of the Worker may fail. All flags, exit codes and refusals are in the [CLI](/docs/cli#cloudflare-export).
<!-- /agents -->

### What hasn't been tried

A check against Cloudflare on 2027-01-01 showed: the upload is also taken from a Worker on legacy migrations, a token with **Workers Scripts: Edit** is enough, the data arrived complete, the Worker was restored after Ctrl-C, a 300 MB object was copied, and alarms ran about 20 seconds late.

A second check the same day ran the command without a proxy: your own code stayed the latest version, the copier's versions were deleted, `wrangler versions secret put`, `wrangler deploy` and a second export worked afterwards, the printed `curl` command restored the Worker after a SIGKILL, a Worker with static assets was refused and `--leave-copier-latest` exported it, and the file was imported.

An export after the objects began to check the signature themselves worked too. Not tried there: queues, crons, mail, Workflows, `--url`, split deployments, and somebody else's upload in the middle of an export. Somebody else's deployment during the copy stayed live.

## Move objects between Organisms

1. Deploy the app to the new Organism with the class.
2. Stop writes. **Anything written after the export is lost.**
3. Export on the old one: `organismctl do shop export Room --out rooms.ndjson`. The app is down while it copies, and the file holds its data unencrypted.
4. Check and import on the new one. Its app is down during the import:

   ```sh
   organismctl do shop import Room rooms.ndjson --check
   organismctl do shop import Room rooms.ndjson
   ```

5. Check your data, then send your traffic to the new app.

As a guide: in one rehearsal between two Organisms on one machine, with a limit of 8 GB, 2,001 objects holding 1.25 GB (one of them 755 MB) took 41 s to export (app down 39 s), 6 s to check (no downtime) and 53 s to import (app down 46 s). That is no figure for Cloudflare.

Large objects need more [memory](/docs/resources#memory-for-an-import) than an import asks for: for an object of several hundred MB, give the app 2 GB or more for the copy.

If the class has another worker or class name than it was first deployed with, add `--names <file>` to both imports ([when you need it](/docs/cli#import)). To reach an Organism over the network, see [from another machine](/docs/cli#from-another-machine).

## What can't move

- **Objects made with `newUniqueId()`** have no name, so they can't move from Cloudflare, or into a class with another identity.
- **Classes with key-value storage on Cloudflare.** Only SQLite-backed classes can be exported from there.
- **Objects in a jurisdiction on Cloudflare.** Names are looked up without one, so such an object is not found.
- **Facets on Cloudflare.** The data of `ctx.facets` is **not in the file**. The command warns of this every time, but can't tell whether there is any. An export from Organism refuses them instead.
- Some tables and values, such as contentless FTS5 tables. An export refuses these and writes no file: see [what cannot be exported](/docs/cli#what-cannot-be-exported).

**`do import --replace` can't be undone.** Export the class it overwrites first.

## Other differences from Cloudflare

- **A binding cannot reach another worker's class**, even in the same app. Expose an RPC method on the worker that hosts the class and call it through a service binding.
- **A class name can appear only once in an app.**
- **Containers attached to a class are refused.**
- **A deployed worker's pinned `name` cannot change**, because it is part of the class identity.
