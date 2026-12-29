# Durable Objects

Durable Objects work on Organism with SQLite storage, alarms, RPC and WebSockets. workerd runs them. Organism gives each app its own storage area, keeps every class's permanent identity, and checks renames and moves before they happen.

A Durable Object is a class instance with a unique name or ID and its own private storage. Requests for one ID all reach the same live object.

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

Every class uses SQLite storage, so `ctx.storage.sql` and the key-value methods are both available. You do not write migrations for new classes. A `storage` choice on the binding has no effect and produces a warning.

## Where objects run

An app has one workerd process, so all its objects run there. There is no choice of region, and objects do not spread over machines. During a deploy, two processes overlap briefly. workerd records one owner for each object in the bucket and sends requests to that owner.

An idle object leaves memory after about ten seconds. The next request creates it again, so keep important state in storage and not only in class fields. All objects in an app share its thread and memory limit.

## Storage and durability

workerd keeps a working SQLite file on the host's disk and sends every committed change to the app's area of the bucket. A write is acknowledged only after the bucket has it. This has two effects:

- Losing the host does not lose acknowledged writes, provided the bucket survives.
- Write speed depends on the bucket. An object store on the same network gives much lower latency than a remote one.

Deleting the app deletes its objects. See [State and recovery](/docs/state-and-recovery) for backups and moving hosts.

## Deploys and crashes

On a deploy, the old process hands its objects to the new one. A `fetch()` that arrives during the handover is forwarded to the new owner. An RPC call can fail once with a retryable error, so retry it when that is safe. Requests already running in an object have about one second to finish, and are then cancelled. They may have done part of their work, so make important operations safe to repeat.

After a crash there is no handover. The new process must wait for the old owner's claim to expire, which takes up to 20 seconds. The app can answer other requests during that time while requests to objects that were in use fail or wait.

## Alarms

An alarm wakes an object at a chosen time, even if it is not in memory. The alarm is stored with the object and is also indexed in the bucket, so another process can find it after a restart.

Alarms run at least once. If the handler throws, workerd retries with a growing delay that starts at two seconds, for up to six retries. An alarm that falls due while Organism is stopped runs after it starts again. After a crash, expect a delay of roughly the 20-second claim period. Write handlers so that running twice is harmless.

Alarms are workerd's own feature. Organism's test suite does not yet exercise a user-defined alarm directly, though queues, cron triggers and workflows all depend on them.

## WebSockets

An ordinary worker or an object can accept WebSockets. workerd also implements the hibernation API (`ctx.acceptWebSocket()`), which lets an object leave memory while its clients stay connected.

Hibernation does not carry a connection to another process. **Every deploy of the app closes its WebSockets**, including a deploy that changes only another worker in the same app. A restart does the same. Clients must reconnect and restore their session from storage. Organism's tests cover a WebSocket on an ordinary worker, but not hibernation.

## Rename a class

Change the class name in code, and tell the stack the old name:

```ts
env: { TALLY: Cloudflare.DurableObject("Tally", { renamedFrom: "Counter" }) },
```

IDs and stored data stay the same. If you keep the binding name and change only `className`, Organism recognises the rename without `renamedFrom`:

```ts
env: { COUNTER: Cloudflare.DurableObject("Counter", { className: "Tally" }) },
```

You can leave the declaration in place after the deploy. Do not remove it and later add it back: the second attempt is refused because the old class no longer exists.

## Move a class to another worker

Declare the class on its new host, name the old host, and remove the class from the old host **in the same deploy**:

```ts
const old = yield* Cloudflare.Worker("OldHost", {
  main: "./src/old.ts", // no longer exports or binds Counter
  compatibility: { date: "2026-09-01" },
});

const api = yield* Cloudflare.Worker("Api", {
  main: "./src/api.ts", // now exports Counter
  compatibility: { date: "2026-09-01" },
  env: {
    OLD: old,
    COUNTER: Cloudflare.DurableObject("Counter", { transferredFrom: "OldHost" }),
  },
});
```

The rules are stricter than on Cloudflare:

- Both workers must already belong to the same app, so they must be joined by service bindings.
- A deploy in which the old host still has the class is refused.
- A class cannot be renamed and moved in one step.
- If you list several former hosts, exactly one must match.
- `transferredFrom` is refused on a fresh stage, because there is no source to verify. Alchemy's Cloudflare provider ignores it in that case. Add it only to stages that hold the data.

Renames and moves stop the old process before starting the new one, so expect a short interruption. If the new process fails to start, Organism restarts the previous version.

## Remove a class

Removing a class from the stack retires it. Its data is **not deleted**, which differs from Cloudflare. The plan warns that the objects stay in the app's storage. If you add the class again under the same name and worker, it serves the same objects.

Organism has no command that deletes one retired class. To reclaim the space, call `ctx.storage.deleteAll()` in the objects before you remove the class, or delete the whole app.

## Other differences from Cloudflare

- **A binding cannot reach another worker's class**, even in the same app. Expose an RPC method on the worker that hosts the class and call it through a service binding.
- **A class name can appear only once in an app.** Two bound workers cannot both host a class called `Counter`.
- **Containers attached to a class are refused.**
- **A worker's name is part of the class identity.** Changing the pinned `name` of a deployed worker is refused.

See also [Workflows](/docs/workflows), [Queues and cron](/docs/queues-and-cron) and [Guarantees](/docs/guarantees).
