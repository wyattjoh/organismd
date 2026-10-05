import tailwindcss from "@tailwindcss/vite";
import react from "@vitejs/plugin-react";
import * as Effect from "effect/Effect";
import { defineConfig, type Plugin } from "vite";
import { configPath, publicAppConfig, publicStatus } from "./src/api.ts";
import { fixtureCommittedConfig, fixtureStatus } from "./src/fixture.ts";

/**
 * Serves the Worker's `/api/*` from the fixture during `vite dev`, so the
 * SPA runs without celld or organismd.
 */
const fixtureApi = (): Plugin => ({
  name: "console-fixture-api",
  configureServer(server) {
    server.middlewares.use("/api/status", (_request, response) => {
      response.setHeader("content-type", "application/json");
      response.end(JSON.stringify(Effect.runSync(publicStatus(fixtureStatus))));
    });
    server.middlewares.use((request, response, next) => {
      const app = configPath(request.url ?? "");
      if (app === undefined) return next();
      const committed = fixtureCommittedConfig(decodeURIComponent(app));
      const config = committed === undefined ? null : Effect.runSync(publicAppConfig(committed));
      response.statusCode = config === null ? 404 : 200;
      response.setHeader("content-type", "application/json");
      response.end(JSON.stringify(config ?? { error: "not found" }));
    });
  },
});

export default defineConfig({
  plugins: [react(), tailwindcss(), fixtureApi()],
});
