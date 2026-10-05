import tailwindcss from "@tailwindcss/vite";
import react from "@vitejs/plugin-react";
import * as Effect from "effect/Effect";
import { defineConfig, type Plugin } from "vite";
import { publicStatus } from "./src/api.ts";

/**
 * Serves the Worker's `/api/status` during `vite dev`, so the SPA runs
 * without celld.
 */
const fixtureApi = (): Plugin => ({
  name: "console-fixture-api",
  configureServer(server) {
    server.middlewares.use("/api/status", (_request, response) => {
      response.setHeader("content-type", "application/json");
      response.end(JSON.stringify(Effect.runSync(publicStatus)));
    });
  },
});

export default defineConfig({
  plugins: [react(), tailwindcss(), fixtureApi()],
});
