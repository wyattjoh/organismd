// An Effect-native Worker that binds a KV namespace, a D1 database, an R2
// bucket, a Queue and a Durable Object through the stock binding layers,
// with one route exercising each.
import * as Cloudflare from "alchemy/Cloudflare";
import * as Effect from "effect/Effect";
import * as Layer from "effect/Layer";
import { HttpServerRequest } from "effect/unstable/http/HttpServerRequest";
import * as HttpServerResponse from "effect/unstable/http/HttpServerResponse";

export const Cache = Cloudflare.KV.Namespace("Cache");
export const Db = Cloudflare.D1.Database("Db");
export const Files = Cloudflare.R2.Bucket("Files");
export const Jobs = Cloudflare.Queues.Queue("Jobs");

export class Counter extends Cloudflare.DurableObject<Counter>()(
  "Counter",
  Effect.gen(function* () {
    const state = yield* Cloudflare.DurableObjectState;
    return Effect.succeed({
      increment: () =>
        Effect.gen(function* () {
          const next = ((yield* state.storage.get<number>("count")) ?? 0) + 1;
          yield* state.storage.put("count", next);
          return next;
        }),
    });
  }),
) {}

export default Cloudflare.Worker(
  "Api",
  { main: import.meta.url, compatibility: { date: "2026-09-01" } },
  Effect.gen(function* () {
    const cache = yield* Cloudflare.KV.ReadWriteNamespace(Cache);
    const db = yield* Cloudflare.D1.QueryDatabase(Db);
    const files = yield* Cloudflare.R2.ReadWriteBucket(Files);
    const jobs = yield* Cloudflare.Queues.WriteQueue(Jobs);
    const counters = yield* Counter;

    const routes: Record<string, Effect.Effect<string, unknown, any>> = {
      "/kv": Effect.gen(function* () {
        yield* cache.put("greeting", "hello from kv");
        return (yield* cache.get("greeting")) ?? "missing";
      }),
      "/d1": Effect.gen(function* () {
        yield* db.prepare("CREATE TABLE IF NOT EXISTS visits (id INTEGER PRIMARY KEY)").run();
        yield* db.prepare("INSERT INTO visits DEFAULT VALUES").run();
        const row = yield* db.prepare("SELECT count(*) AS n FROM visits").first<{ n: number }>();
        return `visits ${row?.n}`;
      }),
      "/r2": Effect.gen(function* () {
        yield* files.put("note.txt", "hello from r2");
        const object = yield* files.get("note.txt");
        return object === null ? "missing" : yield* object.text();
      }),
      "/queue": Effect.gen(function* () {
        yield* jobs.send({ job: "hello" });
        return "sent";
      }),
      "/do": Effect.gen(function* () {
        const count = yield* counters.getByName("shared").increment();
        return `count ${count}`;
      }),
    };

    return {
      fetch: Effect.gen(function* () {
        const request = yield* HttpServerRequest;
        const route = routes[new URL(request.url, "http://localhost").pathname];
        if (route === undefined) {
          return HttpServerResponse.text("not found", { status: 404 });
        }
        return HttpServerResponse.text(
          yield* route.pipe(Effect.catchCause((cause) => Effect.succeed(`failed: ${cause}`))),
        );
      }),
    };
  }).pipe(
    Effect.provide(
      Layer.mergeAll(
        Cloudflare.KV.ReadWriteNamespaceBinding,
        Cloudflare.D1.QueryDatabaseBinding,
        Cloudflare.R2.ReadWriteBucketBinding,
        Cloudflare.Queues.WriteQueueBinding,
      ),
    ),
  ),
);
