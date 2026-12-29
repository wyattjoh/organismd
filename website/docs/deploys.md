# Deploys

A deploy builds your workers, starts a new workerd process beside the one that is serving, waits until it is ready, and then moves traffic to it. If the new process does not become ready, the old one keeps serving. This page follows a deploy from the command to the new traffic, and lists the cases where an app does stop for a moment.

## The words used here

- An **app** is one or more workers joined by service bindings. Its workers deploy together and share one workerd process.
- An **instance** is that running workerd process.
- A **commit** replaces the configuration and code of the whole app.
- A **roll** is the replacement of the old instance by a new one.

workerd runs the code, and hands Durable Objects from one process to the other. Organism decides when to start, publish and stop each process, and records which commit is current.

## From command to traffic

::Diagram{name="roll" caption="The old process serves until the new one is ready and recorded." text="After a commit, the new process starts while the old one keeps serving. When the new process is ready, organismd records it with one conditional write to the registry, then moves traffic to it. The old process hands over its objects and stops. If the new process is not ready in time, it is stopped and the old one keeps serving."}

```sh
bunx --bun alchemy deploy --stage prod
```

1. **The deploy takes a lease on its stack and stage.** A second deploy of the same stack and stage fails at once and names the holder. The lease of a crashed deploy expires after 60 seconds by default.
2. **Alchemy builds and uploads the code.** Code and assets are stored in the bucket under a hash of their content.
3. **Alchemy sends one commit for the app.** If several workers in an app changed, they still change together. If one of them fails to build, none of them is committed.
4. **Organism starts the new instance** on a second local port. No outside traffic reaches it yet.
5. **Organism waits until it is ready.** workerd must open its listeners and answer its own readiness check within `rollTimeoutSeconds`, which is 120 by default.
6. **Organism writes the commit to its registry in the bucket.** From this moment the new version is the current one, and a restart will start it.
7. **Traffic moves.** Tailscale and public routes point to the new port. Organism waits up to 10 seconds for them to leave the old port.
8. **The old instance stops.** workerd hands its Durable Objects to the new instance and exits. After 10 seconds Organism kills it.

A deploy that changes nothing sends no commit and does not restart the app.

## What readiness means

Readiness means that workerd loaded the configuration and is running. Organism does not send a request to your worker. Code that starts correctly but throws on every request passes the check and replaces the working version. Test your app after a deploy.

There is no rollback command. To go back, deploy the earlier code again. This does not undo D1 migrations or changes that the newer code made to stored data.

## Requests during a roll

For most rolls, one of the two instances is serving at every moment. Two limits remain:

- **Long requests can be cut.** Organism gives workerd two seconds to stop. A request to a Durable Object has about one second to finish before it is cancelled, and other connections have just under two. Long downloads, streams and WebSockets are closed, so clients should reconnect.
- **A request at the exact moment of the swap can receive a 503.** Retry it if it is safe to repeat.

If you run your own proxy in front of an app, it must follow the app's current port, because each roll changes it. See [Public hostnames](/docs/public-hostnames).

## Deploys that stop the app first

Some changes cannot run beside the old version. In these cases nothing serves for a short time:

- **The app has D1 migration files.** The new instance starts, the old one stops, the pending SQL runs, and then the new instance is published. This happens on every commit of an app that carries migration files, even if all of them were applied earlier. All pending SQL must finish within `d1.migrationTimeoutSeconds`, 120 by default.
- **A Durable Object class is renamed or moved to another worker.** The old instance stops before the new one starts.
- **One commit both adds and removes worker names.** This also stops the old instance first.

## When a roll fails

| What fails | What serves afterwards |
| --- | --- |
| The build or upload | The old version, untouched |
| The new instance does not become ready | The old version. In a stop-first deploy it is started again |
| A D1 migration on an existing app | The old version, started again. Migration files that finished stay applied |
| A D1 migration on the app's first deploy | Nothing. Alchemy deletes the app it just created |
| The deploy's lease is lost after the commit was recorded | The new version, although the deploy reports an error |

Write migrations that the previous version of your code can tolerate, because that version can end up running against the new schema.

In the last case, run the deploy again. It finds the recorded commit and continues.

## Crashes

If an instance exits, Organism starts the same commit again. The first restart waits one second, and the wait doubles up to 60 seconds. It returns to one second once an instance has stayed up for 60 seconds.

Organism restarts only a process that has exited. It reports an instance that is running but does not answer as not ready, and does not restart it.

```sh
organismctl status
organismctl app show shop
```

After a crash, a Durable Object can stay unavailable for up to 20 seconds, until the ownership lease of the dead process expires. The app can report ready before that.

## Settings

Set the memory limit in your stack, or change it on a running app:

```sh
organismctl app update shop --memory-mb 512
```

A new memory limit causes a roll, because the limit is set when the process starts. Values given to `organismctl app update --env` are stored with the app and do not cause a roll. They are not bindings, and your worker cannot read them. Use the worker's `env` in your stack for that, as described in [Configuration](/docs/configuration).

## Renames

Alchemy identifies a worker by the name you give it in the stack. If you change only that name, Alchemy sees one worker removed and another added. Declare the rename to keep the app and its data:

```ts
const store = yield* Cloudflare.Worker("Store", {
  main: "./worker.ts",
  compatibility: { date: "2026-09-01" },
}).pipe(Alchemy.renamedFrom("Api"));
```

Declare a Durable Object class rename in its binding:

```ts
TALLY: Cloudflare.DurableObject("Tally", { renamedFrom: "Counter" })
```

The `name` property of a deployed worker cannot change, and the plan refuses it. The plan also refuses to join two deployed apps into one, or to split one into two.

## Deletes

> Deleting an app deletes its data. There is no undo and no option to keep the data.

```sh
bunx --bun alchemy destroy --stage prod
organismctl app delete shop
```

Removing the last worker of an app from your stack has the same effect at the next deploy. If you remove one worker of several, the rest of the app stays.

Organism first records that the app is being deleted, then stops it, and then removes its data, credentials, secrets and routes. If the bucket or Tailscale is unreachable, it retries until everything is gone, also after a restart.

Removing only a Durable Object class does not delete its objects. They stay in the bucket, and are served again if you add the class back.

## Related pages

- [State and recovery](/docs/state-and-recovery) explains what the bucket holds.
- [Guarantees](/docs/guarantees) lists what holds under which failure.
- [D1](/docs/d1) covers migrations.
