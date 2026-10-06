---
paths:
  - "packages/console/**"
---

# Console

Keep browser data on the shared `/api/live` WebSocket. `src/worker.ts` routes it to `ConsoleLive`'s fixed `organism` instance; `src/live.ts` adapts Alchemy sockets to `src/feed.ts`, which consumes the authenticated daemon `/events` stream only while viewers are connected. Reconstruct surviving sockets and reconnect upstream when the Durable Object reactivates. Snapshots are transient: organismd remains authoritative, so reconnects need neither persisted snapshots nor replay cursors. Preserve the Worker's explicit credential/profile env bindings and resolve `Organism` clients at runtime. Capture `Effect.context<HttpClient.HttpClient>()` inside the Durable Object's runtime Effect and provide it to detached `Effect.runPromise` calls so they retain the instance's config provider and HTTP client.

Reuse `src/api.ts`'s public status/config projections before broadcasting, and validate frames through `src/messages.ts` in the browser. Cache configs by App and Version; replace the whole config map with each snapshot so removed Apps disappear. Keep upstream addresses, credentials and causes in logs, exposing only the fixed failure frame to viewers. Mark retained snapshots offline until a new valid snapshot arrives.

Use `src/connection.ts` for the single browser connection and `src/data.ts` for React subscriptions. Match the production protocol in Vite's fixture WebSocket handler. Keep Bun tests under `src/*.test.ts`; `worker.test.ts` verifies the real Worker/DO bundle. The deployed celld path is covered by `packages/alchemy/test/stack/console.test.ts`, which requires the Linux integration harness (see [integration-tests.md](integration-tests.md)).

Run `bun install --cwd packages --frozen-lockfile`, then console `format`, `lint`, `typecheck`, `test` and `build` through its package scripts. Typecheck includes the Worker, Durable Object and stack, not only the SPA.
