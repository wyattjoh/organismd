// An Effect-native Worker reading a Brokered secret through `Config`, in its
// handler and in a Durable Object method.
import * as Cloudflare from "alchemy/Cloudflare";
import * as Config from "effect/Config";
import * as Effect from "effect/Effect";
import * as Redacted from "effect/Redacted";
import { HttpServerRequest } from "effect/unstable/http/HttpServerRequest";
import * as HttpServerResponse from "effect/unstable/http/HttpServerResponse";

const ApiKey = Config.Redacted("ORGANISM_TEST_API_KEY");

export class Keeper extends Cloudflare.DurableObject<Keeper>()(
  "Keeper",
  Effect.gen(function* () {
    const key = yield* ApiKey;
    return Effect.succeed({
      key: () => Effect.succeed(`keeper ${Redacted.value(key)}`),
    });
  }),
) {}

export default Cloudflare.Worker(
  "Api",
  { main: import.meta.url, compatibility: { date: "2026-09-01" } },
  Effect.gen(function* () {
    const key = yield* ApiKey;
    const keepers = yield* Keeper;
    return {
      fetch: Effect.gen(function* () {
        const request = yield* HttpServerRequest;
        const { pathname } = new URL(request.url, "http://localhost");
        if (pathname === "/do") {
          return HttpServerResponse.text(yield* keepers.getByName("a").key());
        }
        return HttpServerResponse.text(Redacted.value(key));
      }).pipe(
        Effect.catchCause((cause) => Effect.succeed(HttpServerResponse.text(`failed: ${cause}`))),
      ),
    };
  }),
);
