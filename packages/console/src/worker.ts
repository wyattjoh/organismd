// The console's Primary Worker routes live viewers to one Durable Object;
// celld serves every other path from the built SPA in dist/.
import * as Cloudflare from "alchemy/Cloudflare";
import * as Config from "effect/Config";
import * as Effect from "effect/Effect";
import { HttpServerRequest } from "effect/unstable/http/HttpServerRequest";
import * as HttpServerResponse from "effect/unstable/http/HttpServerResponse";
import ConsoleLive from "./live.ts";

export default class Console extends Cloudflare.Worker<Console>()(
  "Console",
  Effect.gen(function* () {
    // Alchemy folds this flag to true in runtime bundles. Keep the dynamic
    // import behind it so profile storage and provider/build tooling never
    // enter celld, and cold starts use only the deployed env bindings.
    if (globalThis.__ALCHEMY_RUNTIME__) return { main: import.meta.url };
    const { credentials } = yield* Effect.promise(() => import("@wyattjoh/organism-alchemy"));
    const connection = yield* credentials().pipe(Effect.orDie);
    const url = yield* Config.String("ORGANISM_RUNTIME_URL").pipe(
      Config.withDefault(connection.url),
      Effect.orDie,
    );
    return {
      main: import.meta.url,
      env: { ORGANISM_URL: url, ORGANISM_API_TOKEN: connection.token },
      compatibility: { date: "2026-09-01" },
      assets: {
        directory: "./dist",
        notFoundHandling: "single-page-application" as const,
        runWorkerFirst: ["/api/*"],
      },
    };
  }),
  Effect.gen(function* () {
    const live = yield* ConsoleLive;
    return {
      fetch: Effect.gen(function* () {
        const request = yield* HttpServerRequest;
        const { pathname } = new URL(request.url, "http://localhost");
        if (pathname !== "/api/live") {
          return HttpServerResponse.jsonUnsafe({ error: "not found" }, { status: 404 });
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
