// An Effect-native Worker, a member of its caller's App, that greets over RPC and over fetch.
import * as Cloudflare from "@alchemy.run/cloudflare";
import * as Effect from "effect/Effect";
import * as HttpServerResponse from "effect/http/HttpServerResponse";

const GREETING = "hello";

export default class Greeter extends Cloudflare.Worker<
  Greeter,
  { greet: (name: string) => Effect.Effect<string> }
>()(
  "Greeter",
  { main: import.meta.url, compatibility: { date: "2026-09-01" } },
  Effect.succeed({
    greet: (name: string) => Effect.succeed(`${GREETING}, ${name}`),
    fetch: Effect.succeed(HttpServerResponse.text(`${GREETING} over fetch`)),
  }),
) {}
