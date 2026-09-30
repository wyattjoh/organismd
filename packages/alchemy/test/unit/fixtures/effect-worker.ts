import * as Cloudflare from "alchemy/Cloudflare";
import * as Effect from "effect/Effect";
import * as HttpServerResponse from "effect/unstable/http/HttpServerResponse";

export default Cloudflare.Worker(
  "Api",
  { main: import.meta.url },
  Effect.succeed({
    fetch: Effect.gen(function* () {
      const { greet } = yield* Effect.promise(() => import("./lazy.ts"));
      return HttpServerResponse.text(greet());
    }),
  }),
);
