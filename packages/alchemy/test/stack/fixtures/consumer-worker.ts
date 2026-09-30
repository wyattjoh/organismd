// A Primary Worker whose Queue Consumers are declared as explicit
// `Cloudflare.Queues.Consumer` resources in the stack. It sends to `Jobs`,
// retries every job whose id starts with `fail` so it lands in the Consumer's
// dead-letter queue, and records what each queue delivers in KV. It never
// names the dead-letter queue, so nothing makes it depend on that Queue.
import { RuntimeContext } from "alchemy";
import * as Cloudflare from "alchemy/Cloudflare";
import * as Effect from "effect/Effect";
import * as Layer from "effect/Layer";
import { HttpServerRequest } from "effect/unstable/http/HttpServerRequest";
import * as HttpServerResponse from "effect/unstable/http/HttpServerResponse";

export const Seen = Cloudflare.KV.Namespace("Seen");
export const Jobs = Cloudflare.Queues.Queue("Jobs");

type Batch = {
  queue: string;
  messages: { body: { id: string }; ack: () => void; retry: () => void }[];
};

export default Cloudflare.Worker(
  "Api",
  { main: import.meta.url, compatibility: { date: "2026-09-01" } },
  Effect.gen(function* () {
    const seen = yield* Cloudflare.KV.ReadWriteNamespace(Seen);
    const jobs = yield* Cloudflare.Queues.WriteQueue(Jobs);
    const jobsName = yield* (yield* Jobs).queueName;
    const runtime = (yield* RuntimeContext) as any;
    yield* runtime.listen((event: { type?: string; input?: unknown }) => {
      if (event?.type !== "queue") return;
      const batch = event.input as Batch;
      return Effect.gen(function* () {
        const fromJobs = batch.queue === (yield* jobsName);
        for (const message of batch.messages) {
          const { id } = message.body;
          if (!fromJobs) {
            yield* seen.put(`dead:${id}`, `dead ${id} from ${batch.queue}`);
            message.ack();
          } else if (id.startsWith("fail")) {
            message.retry();
          } else {
            yield* seen.put(`job:${id}`, `consumed ${id}`);
            message.ack();
          }
        }
      });
    });

    return {
      fetch: Effect.gen(function* () {
        const request = yield* HttpServerRequest;
        const url = new URL(request.url, "http://localhost");
        const id = url.searchParams.get("id") ?? "";
        const reply: Effect.Effect<string, unknown, any> =
          url.pathname === "/send"
            ? jobs.send({ id }).pipe(Effect.as("sent"))
            : url.pathname === "/job"
              ? seen.get(`job:${id}`).pipe(Effect.map((value) => value ?? "pending"))
              : url.pathname === "/dead"
                ? seen.get(`dead:${id}`).pipe(Effect.map((value) => value ?? "pending"))
                : Effect.succeed("not found");
        return HttpServerResponse.text(
          yield* reply.pipe(Effect.catchCause((cause) => Effect.succeed(`failed: ${cause}`))),
        );
      }),
    };
  }).pipe(
    Effect.provide(
      Layer.mergeAll(Cloudflare.KV.ReadWriteNamespaceBinding, Cloudflare.Queues.WriteQueueBinding),
    ),
  ),
);
