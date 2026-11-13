// An Effect-native Worker answering with its own URL, read at request time
// through `Cloudflare.Worker.URL`.
import * as Cloudflare from "@alchemy.run/cloudflare";
import * as Effect from "effect/Effect";
import * as HttpServerResponse from "effect/http/HttpServerResponse";

export default Cloudflare.Worker(
  "Web",
  { main: import.meta.url, compatibility: { date: "2026-09-01" } },
  Effect.gen(function* () {
    const url = yield* Cloudflare.Worker.URL;
    return {
      fetch: Effect.gen(function* () {
        return HttpServerResponse.text(yield* url);
      }).pipe(
        Effect.catchCause((cause) => Effect.succeed(HttpServerResponse.text(`failed: ${cause}`))),
      ),
    };
  }),
);
