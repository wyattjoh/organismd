// The console's Worker routes live viewers to one Durable Object and serves
// every other path from its SPA, the Vite Website it binds as `SITE`.
import * as Cloudflare from "@alchemy.run/cloudflare";
import * as Config from "effect/Config";
import * as Effect from "effect/Effect";
import * as Option from "effect/Option";
import * as Redacted from "effect/Redacted";
import * as HttpServerRequest from "effect/http/HttpServerRequest";
import * as HttpServerResponse from "effect/http/HttpServerResponse";
import ConsoleLive from "./live.ts";

export default class Console extends Cloudflare.Worker<Console>()(
  "Console",
  Effect.gen(function* () {
    // Alchemy folds this flag to true in runtime bundles. Keep the dynamic
    // import behind it so profile storage and provider/build tooling never
    // enter the Worker, and cold starts use only the deployed env bindings.
    if (globalThis.__ALCHEMY_RUNTIME__) return { main: import.meta.url };
    const [{ ApiToken, credentials }, { default: Site }] = yield* Effect.promise(() =>
      Promise.all([import("@wyattjoh/organism-alchemy"), import("./site.ts")]),
    );
    const connection = yield* credentials().pipe(Effect.orDie);
    const runtimeUrl = yield* Config.option(Config.String("ORGANISM_RUNTIME_URL")).pipe(
      Effect.orDie,
    );
    // The Worker never holds the credential that deploys it: it is public,
    // and only reads. The stack keeps an observer token for it, unless the
    // deploy brings one, as it must when it may not mint tokens.
    const override = Option.match(
      yield* Config.option(Config.Redacted("ORGANISM_RUNTIME_TOKEN")).pipe(Effect.orDie),
      { onNone: () => "", onSome: (value) => Redacted.value(value).trim() },
    );
    if (override !== "" && override === Redacted.value(connection.token).trim()) {
      return yield* Effect.die(
        new Error(
          "Console: ORGANISM_RUNTIME_TOKEN is the token that deploys; unset it, " +
            "or set it to an observer API token",
        ),
      );
    }
    const token =
      override === ""
        ? (yield* ApiToken("ConsoleToken", { role: "observer" })).value
        : Redacted.make(override);
    // The App's name, pinned so it stays put; the stack test deploys
    // another name its Organism lets reach the API.
    const name = yield* Config.String("ORGANISM_CONSOLE_NAME").pipe(
      Config.withDefault("console"),
      Effect.orDie,
    );
    return {
      name,
      main: import.meta.url,
      env: {
        ...(Option.isSome(runtimeUrl)
          ? { ORGANISM_RUNTIME_URL: runtimeUrl.value }
          : { ORGANISM_URL: connection.url }),
        ORGANISM_API_TOKEN: token,
        SITE: yield* Site,
      },
      compatibility: { date: "2026-09-01" },
    };
  }),
  Effect.gen(function* () {
    const live = yield* ConsoleLive;
    const env = yield* Cloudflare.Workers.WorkerEnvironment;
    return {
      fetch: Effect.gen(function* () {
        const request = yield* HttpServerRequest.HttpServerRequest;
        const { pathname } = new URL(request.url, "http://localhost");
        if (pathname.startsWith("/api/") && pathname !== "/api/live") {
          return HttpServerResponse.jsonUnsafe({ error: "not found" }, { status: 404 });
        }
        if (pathname !== "/api/live") {
          const site = env.SITE as { fetch: (request: Request) => Promise<Response> };
          const forwarded = yield* HttpServerRequest.toWeb(request);
          const reply = yield* Effect.promise(() => site.fetch(forwarded));
          // The SPA answers a missing asset with its page, which `_headers`
          // would have browsers keep under that URL for a year.
          if (
            pathname.startsWith("/assets/") &&
            reply.headers.get("content-type")?.startsWith("text/html")
          ) {
            return HttpServerResponse.text("not found", {
              status: 404,
              headers: { "cache-control": "no-store" },
            });
          }
          return HttpServerResponse.fromWeb(reply);
        }
        if (request.method !== "GET" || request.headers.upgrade?.toLowerCase() !== "websocket") {
          return HttpServerResponse.text("WebSocket upgrade required", { status: 426 });
        }
        return yield* live.getByName("organism").fetch(request);
      }).pipe(
        Effect.catchCause((cause) =>
          Effect.logError("Console live connection failed", cause).pipe(
            Effect.as(
              HttpServerResponse.jsonUnsafe({ error: "Couldn't reach Organism" }, { status: 502 }),
            ),
          ),
        ),
      ),
    };
  }),
) {}
