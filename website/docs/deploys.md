# Deploys

A deploy starts the new version beside the old one, and moves traffic once it is ready. If it never is, the old one keeps serving. A few changes [stop the app first](/docs/deploys#deploys-that-stop-the-app-first).

## From command to traffic

An app's workers always deploy together. The running process is called an **instance**, and replacing it is called a **roll**.

::Diagram{name="roll" caption="The old process serves until the new one is ready and recorded." text="After a commit, the new process starts while the old one keeps serving. When the new process is ready, organismd records it with one conditional write to the registry, then moves traffic to it. The old process hands over its objects and stops. If the new process is not ready in time, it is stopped and the old one keeps serving."}

```sh
bunx --bun alchemy deploy --stage prod
```

1. **The deploy takes a lease on its stack and stage.** A second deploy of the same stack and stage fails at once and names the holder.<!-- agents --> The lease of a crashed deploy expires after 60 seconds by default.<!-- /agents -->
2. **Alchemy builds and uploads the code.** If one worker in an app fails to build, none of them is committed.
3. **Alchemy sends one commit for the app**, and Organism starts the new instance on a second local port.
4. **Organism waits until it is ready**, for up to `rollTimeoutSeconds`, which is 120 by default.
5. **Organism records the commit in the bucket.** From this moment the new version is the current one, and a restart will start it.
6. **Traffic moves** to the new port, and the old instance hands over its Durable Objects and stops.

A deploy that changes nothing does not restart the app.

## Test after a deploy

Ready means that workerd loaded the configuration and is running. Organism does not send a request to your worker. Code that starts correctly but throws on every request replaces the working version.

There is no rollback command. To go back, deploy the earlier code again. This does not undo D1 migrations or changes that the newer code made to stored data.

## Deploy history

Organism keeps each app's last 50 deploys: when, from which stack and stage, and which workers changed. A deploy that changes nothing is not listed. A deploy from a clean git checkout also records the commit and its repository. `GET /apps/{name}/deploys` on [the API](/docs/observability#the-api) returns them, newest first, and [the console](/docs/observability#the-console) lists them on each app's Deploys page.

<!-- agents -->
Each entry has `time` (Unix milliseconds), `generation`, `version`, `stack` and `stage` (when the app has them), `workers` (`script`, `role`, `artifact`), `changed` (scripts added, removed or with new code; empty when only variables, secrets or settings changed) and, after a restart found a deploy that was never written, `recovered: true`. `source` (`commit`, and `repository` when the remote has a web address) is there when Alchemy ran in a git checkout with no changes, untracked files included, on the same commit when the deploy started and when it was committed, and organismd takes it. Variables, secrets and access rules are never in it. The history is written after the deploy succeeds, so it can trail it by a moment.
<!-- /agents -->

## Requests during a roll

- **Long requests can be cut.** A request to a Durable Object has about one second to finish, and other connections have just under two. Long downloads, streams and WebSockets are closed, so clients should reconnect.
- **A request at the exact moment of the swap can receive a 503.** Retry it if it is safe to repeat.

If you run your own proxy in front of an app, it must follow the app's [current port](/docs/resources), because each roll changes it.

## Deploys that stop the app first

In these cases nothing serves for a short time:

- **The app has D1 migration files.** This happens on every commit of such an app, even if all the files were applied earlier. All pending SQL must finish within `d1.migrationTimeoutSeconds`, 120 by default.<!-- agents --> If the old instance hangs or has just crashed, the deploy first waits up to about 35 seconds until its databases are free. If the old instance stops before it has released a database, as it can when storage is slow, the deploy tries again for up to 24 seconds, within the same time limit.<!-- /agents -->
- **A Durable Object class is renamed or moved to another worker.**
- **One commit both adds and removes worker names.**

**An export or import of Durable Objects also stops the app**, and deploys are refused meanwhile. After an import that failed halfway, they are refused until you [repeat or discard it](/docs/cli#if-an-import-fails).

## When a roll fails

| What fails | What serves afterwards |
| --- | --- |
| The build or upload | The old version, untouched |
| The new instance does not become ready | The old version. In a stop-first deploy it is started again |
| A D1 migration on an existing app | The old version, started again. Migration files that finished stay applied |
<!-- agents -->
| A D1 migration on the app's first deploy | Nothing. Alchemy deletes the app it just created |
<!-- /agents -->
<!-- agents -->
| The deploy's lease is lost after the commit was recorded | The new version, although the deploy reports an error. Run the deploy again |
<!-- /agents -->

Write migrations that the previous version of your code can tolerate, because that version can end up running against the new schema.

<!-- agents -->
## Size limits

Organism refuses a deploy that is over one of these fixed limits, and names the field and the limit. An app that was deployed before a limit existed keeps running, and must fit at its next deploy.

| For one app | Limit |
| --- | --- |
| Workers | 64 |
| Workers with a Tailscale service | 64 |
| Public hostnames | 64 |
| Tailscale tags on one service, or on an app's machine | 16 |
| Plain variables, names and values | 8 MiB, counted once for each worker |
| Built code, configuration and D1 migrations of all workers | 256 MiB as stored, counted once for each worker |

| For one worker | Limit |
| --- | --- |
| Configuration | 1 MiB |
| D1 databases | 32 |
| Durable Object classes | 256 |
| D1 migration files | 1,000 |
| WebAssembly modules | 64 |

"Counted once for each worker" means that two workers which share the same code or variables count them twice. Static files are not part of the built code and have [their own limits](/docs/static-assets).
<!-- /agents -->

<!-- agents -->
## Crashes

If an instance exits, Organism starts the same commit again. The first restart waits one second, and the wait doubles up to 60 seconds. It resets once an instance has stayed up for 60 seconds. An instance that is running but does not answer is reported as not ready, and is not restarted.

```sh
organismctl status
organismctl app show shop
```

After a crash, a Durable Object can stay unavailable for up to 20 seconds, even if the app reports ready before that.
<!-- /agents -->

## Renames

If you change only a worker's name in the stack, Alchemy sees one worker removed and another added. Declare the rename to keep the app and its data:

```ts
const store = yield* Cloudflare.Worker("Store", {
  main: "./worker.ts",
  compatibility: { date: "2026-09-01" },
}).pipe(Alchemy.renamedFrom("Api"));
```

Declare a [Durable Object class](/docs/durable-objects) rename in its binding:

```ts
TALLY: Cloudflare.DurableObject("Tally", { renamedFrom: "Counter" })
```

The plan refuses a change to the `name` property of a deployed worker. It also refuses to join two deployed apps into one, or to split one into two.

## Deletes

> Deleting an app deletes its data. There is no undo and no option to keep the data.

```sh
bunx --bun alchemy destroy --stage prod
organismctl app delete shop
```

Removing the last worker of an app from your stack has the same effect at the next deploy. If you remove one worker of several, the rest of the app stays.

<!-- agents -->
If the bucket or Tailscale is unreachable, Organism retries the delete until everything is gone, also after a restart.
<!-- /agents -->

<!-- agents -->
Removing only a Durable Object class does not delete its objects. They are served again if you add the class back.
<!-- /agents -->
