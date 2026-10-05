// PROTOTYPE: the console's Primary Worker. It answers `/api/status` and
// `/api/apps/{name}/config` with the fixtures, decoded through the public schema so private fields are dropped;
// celld serves every other path from the built SPA in `dist/`.
import * as Cloudflare from "alchemy/Cloudflare";
import * as Effect from "effect/Effect";
import { HttpServerRequest } from "effect/unstable/http/HttpServerRequest";
import * as HttpServerResponse from "effect/unstable/http/HttpServerResponse";
import { configPath, publicAppConfig, publicStatus } from "./api.ts";

export default Cloudflare.Worker(
  "Console",
  {
    main: import.meta.url,
    compatibility: { date: "2026-09-01" },
    assets: {
      directory: "./dist",
      notFoundHandling: "single-page-application",
      runWorkerFirst: ["/api/*"],
    },
  },
  Effect.succeed({
    fetch: Effect.gen(function* () {
      const request = yield* HttpServerRequest;
      const { pathname } = new URL(request.url, "http://localhost");
      const headers = { "cache-control": "no-store" };
      if (pathname === "/api/status") {
        return yield* HttpServerResponse.json(yield* publicStatus, { headers });
      }
      const app = configPath(pathname);
      const config = app === undefined ? null : yield* publicAppConfig(decodeURIComponent(app));
      if (config === null) {
        return HttpServerResponse.jsonUnsafe({ error: "not found" }, { status: 404 });
      }
      return yield* HttpServerResponse.json(config, { headers });
    }).pipe(
      Effect.catchCause((cause) =>
        Effect.succeed(HttpServerResponse.jsonUnsafe({ error: String(cause) }, { status: 500 })),
      ),
    ),
  }),
);
