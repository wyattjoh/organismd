---
paths:
  - "packages/console/**"
---

# Console

Keep browser data on the shared `/api/live` WebSocket. `src/worker.ts` routes it to `ConsoleLive`'s fixed `organism` instance; `src/live.ts` adapts Alchemy sockets to `src/feed.ts`, which consumes the authenticated daemon `/events` stream only while viewers are connected. Reconstruct surviving sockets and reconnect upstream when the Durable Object reactivates. Snapshots are transient: organismd remains authoritative, so reconnects need neither persisted snapshots nor replay cursors. Preserve the Worker's explicit credential/profile env bindings and resolve `Organism` clients at runtime. In Worker props, use `if (globalThis.__ALCHEMY_RUNTIME__) return { main: import.meta.url };` before `yield* Effect.promise(() => import("@wyattjoh/organism-alchemy"))`: Alchemy folds the flag during bundling, keeping profile storage and build tooling out of celld and cold starts free of deploy-time credential resolution. Use `Cloudflare.Worker<Console>()` for Effect-valued props. Bind `ORGANISM_RUNTIME_URL` (Alchemy Config, falling back to the profile URL) as the Worker's `ORGANISM_URL`; keep the deployment client's URL unchanged. Capture `Effect.context<HttpClient.HttpClient>()` inside the Durable Object's runtime Effect and provide it to detached `Effect.runPromise` calls so they retain the instance's config provider and HTTP client.

Reuse `src/api.ts`'s public status/config projections before broadcasting, and validate frames through `src/messages.ts` in the browser. Cache configs by App and Version; replace the whole config map with each snapshot so removed Apps disappear. Keep upstream addresses, credentials and causes in logs, exposing only the fixed failure frame to viewers. Mark retained snapshots offline until a new valid snapshot arrives.

Use `src/connection.ts` for the single browser connection and `src/data.ts` for React subscriptions. Match the production protocol in Vite's fixture WebSocket handler. Keep Bun tests under `src/*.test.ts`; `worker.test.ts` verifies the real Worker/DO bundle. `stack.test.ts` compiles `alchemy.run.ts` in local mode and asserts the console App asks for no public endpoint. The deployed celld path is covered by `packages/alchemy/test/stack/console.test.ts`, which requires the integration harness (see [integration-tests.md](integration-tests.md)).

Run `bun install --cwd packages --frozen-lockfile`, then console `format`, `lint`, `typecheck`, `test` and `build` through its package scripts. Typecheck includes the Worker, Durable Object and stack, not only the SPA.

Under the Landlock Node sandbox the console's Node can reach organismd's TCP API only when the daemon config names its App in `sandbox.apiApps`; the stack runner names `console-live`, the fixed App name `test/stack/console.test.ts` deploys.
