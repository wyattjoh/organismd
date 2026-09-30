// A Primary Worker that calls a Co-hosted Worker over a service binding,
// consumes the Queue it sends to, and runs a cron, recording what the
// consumer and the cron see in KV so a request can observe them.
import * as Cloudflare from "alchemy/Cloudflare";
import * as Effect from "effect/Effect";
import * as Layer from "effect/Layer";
import * as Stream from "effect/Stream";
import { HttpServerRequest } from "effect/unstable/http/HttpServerRequest";
import * as HttpServerResponse from "effect/unstable/http/HttpServerResponse";
import Helper from "./helper.ts";

export const Seen = Cloudflare.KV.Namespace("Seen");
export const Jobs = Cloudflare.Queues.Queue("Jobs");

export default Cloudflare.Worker(
  "Api",
  { main: import.meta.url, compatibility: { date: "2026-09-01" } },
  Effect.gen(function* () {
    const helper = yield* Cloudflare.Workers.bindWorker(Helper);
    const seen = yield* Cloudflare.KV.ReadWriteNamespace(Seen);
    const jobs = yield* Cloudflare.Queues.WriteQueue(Jobs);
    yield* Cloudflare.Queues.consumeQueueMessages<{ id: string }>(yield* Jobs, (messages) =>
      Stream.runForEach(messages, (message) =>
        seen.put(`job:${message.body.id}`, `consumed ${message.body.id}`),
      ),
    );
    yield* Cloudflare.Workers.cron("* * * * *", (controller) =>
      seen.put("cron", `fired ${controller.cron}`),
    );

    return {
      fetch: Effect.gen(function* () {
        const request = yield* HttpServerRequest;
        const url = new URL(request.url, "http://localhost");
        const id = url.searchParams.get("id") ?? "";
        const reply: Effect.Effect<string, unknown, any> =
          url.pathname === "/helper"
            ? helper.greet("organism")
            : url.pathname === "/send"
              ? jobs.send({ id }).pipe(Effect.as("sent"))
              : url.pathname === "/job"
                ? seen.get(`job:${id}`).pipe(Effect.map((value) => value ?? "pending"))
                : url.pathname === "/cron"
                  ? seen.get("cron").pipe(Effect.map((value) => value ?? "pending"))
                  : Effect.succeed("not found");
        return HttpServerResponse.text(
          yield* reply.pipe(Effect.catchCause((cause) => Effect.succeed(`failed: ${cause}`))),
        );
      }),
    };
  }).pipe(
    Effect.provide(
      Layer.mergeAll(
        Cloudflare.KV.ReadWriteNamespaceBinding,
        Cloudflare.Queues.WriteQueueBinding,
        Cloudflare.Queues.EventSourceLive,
        Cloudflare.Workers.CronEventSourceLive,
      ),
    ),
  ),
);
