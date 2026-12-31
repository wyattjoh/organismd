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

## Other differences from Cloudflare

- **A binding cannot reach another worker's class**, even in the same app. Expose an RPC method on the worker that hosts the class and call it through a service binding.
- **A class name can appear only once in an app.**
- **Containers attached to a class are refused.**
- **A deployed worker's pinned `name` cannot change**, because it is part of the class identity.
