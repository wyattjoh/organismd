// An Effect-native Worker hosting the Workflow `Orders`: a step that fails
// its first attempt and is retried, a step that reads a Brokered secret, a
// sleep, a marker in `Marks` set right before it waits for an event, and the
// wait, driven over HTTP through the Workflow's handle.
import * as Cloudflare from "@alchemy.run/cloudflare";
import * as Config from "effect/Config";
import * as Effect from "effect/Effect";
import * as Redacted from "effect/Redacted";
import { HttpServerRequest } from "effect/http/HttpServerRequest";
import * as HttpServerResponse from "effect/http/HttpServerResponse";

const ApiKey = Config.Redacted("ORGANISM_TEST_API_KEY");

export const Marks = Cloudflare.KV.Namespace("Marks");

export class Orders extends Cloudflare.Workflow<Orders>()(
  "Orders",
  Effect.gen(function* () {
    const key = yield* ApiKey;
    const marks = yield* Cloudflare.KV.ReadWriteNamespace(Marks);
    return Effect.fn(function* (input: { id: string }) {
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
      const secret = yield* Cloudflare.Workflows.task(
        "secret",
        Effect.sync(() => Redacted.value(key)),
      );
      yield* Cloudflare.Workflows.sleep("cooldown", "2 seconds");
      yield* Cloudflare.Workflows.task("mark", marks.put(input.id, "waiting").pipe(Effect.orDie));
      const event = yield* Cloudflare.Workflows.waitForEvent<{ ok: boolean }>("approval", {
        type: "approval",
        timeout: "10 minutes",
      });
      return { id: input.id, attempts, secret, approved: event.payload.ok };
    });
  }),
) {}

export default Cloudflare.Worker(
  "Api",
  { main: import.meta.url, compatibility: { date: "2026-09-01" } },
  Effect.gen(function* () {
    const orders = yield* Orders;
    const marks = yield* Cloudflare.KV.ReadWriteNamespace(Marks);
    return {
      fetch: Effect.gen(function* () {
        const request = yield* HttpServerRequest;
        const url = new URL(request.url, "http://localhost");
        const id = url.searchParams.get("id") ?? "";
        if (url.pathname === "/start") {
          const instance = yield* orders.create({ id, params: { id } });
          return HttpServerResponse.text(instance.id);
        }
        if (url.pathname === "/marked") {
          return HttpServerResponse.text(`marked ${(yield* marks.get(id)) ?? "none"}`);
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
  }).pipe(Effect.provide(Cloudflare.KV.ReadWriteNamespaceBinding)),
);
