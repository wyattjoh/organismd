// A Worker that only runs as a Co-hosted Worker: the Primary Worker calls its
// `greet` method over a service binding.
import * as Cloudflare from "alchemy/Cloudflare";
import * as Effect from "effect/Effect";
import * as HttpServerResponse from "effect/unstable/http/HttpServerResponse";

export default Cloudflare.Worker(
  "Helper",
  { main: import.meta.url, compatibility: { date: "2026-09-01" } },
  Effect.gen(function* () {
    return {
      fetch: Effect.succeed(HttpServerResponse.text("helper")),
      greet: (name: string) => Effect.succeed(`GREETING ${name}`),
    };
  }),
);
