// An Effect-native Worker hosting the Workflow `Orders`: a step that fails
// its first attempt and is retried, a sleep, and a wait for an event, driven
// over HTTP through the Workflow's handle.
import * as Cloudflare from "@alchemy.run/cloudflare";
import * as Effect from "effect/Effect";
import { HttpServerRequest } from "effect/http/HttpServerRequest";
import * as HttpServerResponse from "effect/http/HttpServerResponse";

export class Orders extends Cloudflare.Workflow<Orders>()(
  "Orders",
  Effect.succeed(
    Effect.fn(function* (input: { id: string }) {
      const attempts = yield* Cloudflare.Workflows.task(
        "charge",
        Effect.gen(function* () {
          const context = yield* Cloudflare.Workflows.WorkflowStepContext;
          if (context.attempt < 2) {
            return yield* Effect.fail(new Error("transient"));
          }
          return context.attempt;
        }),
        { retries: { limit: 3, delay: "1 second" } },
      );
      yield* Cloudflare.Workflows.sleep("cooldown", "2 seconds");
      const event = yield* Cloudflare.Workflows.waitForEvent<{ ok: boolean }>("approval", {
        type: "approval",
        timeout: "10 minutes",
      });
      return { id: input.id, attempts, approved: event.payload.ok };
    }),
  ),
) {}

export default Cloudflare.Worker(
  "Api",
  { main: import.meta.url, compatibility: { date: "2026-09-01" } },
  Effect.gen(function* () {
    const orders = yield* Orders;
    return {
      fetch: Effect.gen(function* () {
        const request = yield* HttpServerRequest;
        const url = new URL(request.url, "http://localhost");
        const id = url.searchParams.get("id") ?? "";
        if (url.pathname === "/start") {
          const instance = yield* orders.create({ id, params: { id } });
          return HttpServerResponse.text(instance.id);
        }
        const instance = yield* orders.get(id);
        if (url.pathname === "/event") {
          yield* instance.sendEvent({ type: "approval", payload: { ok: true } });
          return HttpServerResponse.text("sent");
        }
        return HttpServerResponse.text(JSON.stringify(yield* instance.status()));
      }).pipe(
        Effect.catchCause((cause) => Effect.succeed(HttpServerResponse.text(`failed: ${cause}`))),
      ),
    };
  }),
);
