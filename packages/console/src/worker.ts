// The console's Primary Worker. It answers `/api/status` and
// `/api/apps/{name}/config` from organismd's API, cut down to the public
// schema so private fields are dropped; celld serves every other path from
// the built SPA in `dist/`.
import { credentials } from "@wyattjoh/organism-alchemy";
import * as Cloudflare from "alchemy/Cloudflare";
import * as Effect from "effect/Effect";
import * as FetchHttpClient from "effect/unstable/http/FetchHttpClient";
import { HttpServerRequest } from "effect/unstable/http/HttpServerRequest";
import * as HttpServerResponse from "effect/unstable/http/HttpServerResponse";
import { configPath, publicAppConfig, publicStatus } from "./api.ts";
import { Organism } from "./organism.ts";

const notFound = HttpServerResponse.jsonUnsafe({ error: "not found" }, { status: 404 });

export default Cloudflare.Worker(
  "Console",
  Effect.gen(function* () {
    const connection = yield* credentials().pipe(Effect.orDie);
    return {
      main: import.meta.url,
      env: { ORGANISM_URL: connection.url, ORGANISM_API_TOKEN: connection.token },
      compatibility: { date: "2026-09-01" },
      assets: {
        directory: "./dist",
        notFoundHandling: "single-page-application" as const,
        runWorkerFirst: ["/api/*"],
      },
    };
  }),
  Effect.gen(function* () {
    const organism = yield* Organism;
    return {
      fetch: Effect.gen(function* () {
        const request = yield* HttpServerRequest;
        const { pathname } = new URL(request.url, "http://localhost");
        const headers = { "cache-control": "no-store" };
        if (pathname === "/api/status") {
          return yield* HttpServerResponse.json(yield* publicStatus(yield* organism.status), {
            headers,
          });
        }
        const app = configPath(pathname);
        if (app === undefined) return notFound;
        const committed = yield* organism.config(decodeURIComponent(app));
        const config = committed === undefined ? null : yield* publicAppConfig(committed);
        if (config === null) return notFound;
        return yield* HttpServerResponse.json(config, { headers });
      }).pipe(
        // The cause can name organismd's address or echo its errors, so it
        // goes to the log, never to anonymous viewers.
        Effect.catchCause((cause) =>
          Effect.logError("Console API request failed", cause).pipe(
            Effect.as(
              HttpServerResponse.jsonUnsafe({ error: "Couldn't reach Organism" }, { status: 502 }),
            ),
          ),
        ),
      ),
    };
  }).pipe(Effect.provide(FetchHttpClient.layer)),
);
