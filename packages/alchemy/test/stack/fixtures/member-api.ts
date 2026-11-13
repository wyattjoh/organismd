// An Effect-native Worker reaching the Greeter it shares an App with through
// `bindWorker` (RPC) and `Fetch`.
import * as Cloudflare from "@alchemy.run/cloudflare";
import * as Effect from "effect/Effect";
import * as HttpClientRequest from "effect/http/HttpClientRequest";
import { HttpServerRequest } from "effect/http/HttpServerRequest";
import * as HttpServerResponse from "effect/http/HttpServerResponse";
import Greeter from "./greeter.ts";

export default Cloudflare.Worker(
  "Api",
  { main: import.meta.url, compatibility: { date: "2026-09-01" } },
  Effect.gen(function* () {
    const greeter = yield* Cloudflare.Workers.bindWorker(Greeter);
    const fetchGreeter = yield* Cloudflare.Workers.Fetch(yield* Greeter);

    const routes: Record<string, Effect.Effect<string, unknown, any>> = {
      "/rpc": greeter.greet("api"),
      "/fetch": fetchGreeter(HttpClientRequest.get("http://greeter/")).pipe(
        Effect.flatMap((response) => response.text),
      ),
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
  }).pipe(Effect.provide(Cloudflare.Workers.FetchBinding)),
);
