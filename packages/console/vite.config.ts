import tailwindcss from "@tailwindcss/vite";
import react from "@vitejs/plugin-react";
import * as Effect from "effect/Effect";
import { defineConfig, type Plugin } from "vite";
import { WebSocketServer } from "ws";
import { publicAppConfig, publicStatus } from "./src/api.ts";
import { fixtureCommittedConfig, fixtureStatus } from "./src/fixture.ts";
import type { Snapshot } from "./src/messages.ts";

/**
 * Serves the production WebSocket protocol from fixtures during vite dev,
 * so the SPA runs without celld or organismd.
 */
const fixtureFeed = (): Plugin => ({
  name: "console-fixture-feed",
  configureServer(server) {
    const sockets = new WebSocketServer({ noServer: true });
    const snapshot = () => {
      const status = Effect.runSync(publicStatus(fixtureStatus));
      return JSON.stringify({
        type: "snapshot",
        status,
        configs: Object.fromEntries(
          status.apps.map((app) => {
            const committed = fixtureCommittedConfig(app.name);
            return [
              app.name,
              committed === undefined ? null : Effect.runSync(publicAppConfig(committed)),
            ];
          }),
        ),
      } satisfies Snapshot);
    };
    const upgrade = (
      request: import("node:http").IncomingMessage,
      socket: import("node:stream").Duplex,
      head: Buffer,
    ) => {
      if (new URL(request.url ?? "/", "http://localhost").pathname !== "/api/live") return;
      sockets.handleUpgrade(request, socket, head, (client) => {
        sockets.emit("connection", client, request);
      });
    };
    server.httpServer?.on("upgrade", upgrade);
    sockets.on("connection", (socket) => {
      socket.send(snapshot());
      socket.on("message", () => socket.close(1008, "Read-only feed"));
      socket.on("error", () => socket.terminate());
    });
    const timer = setInterval(() => {
      if (sockets.clients.size === 0) return;
      const message = snapshot();
      for (const socket of sockets.clients) {
        if (socket.readyState === socket.OPEN) socket.send(message);
      }
    }, 5_000);
    server.httpServer?.once("close", () => {
      clearInterval(timer);
      server.httpServer?.off("upgrade", upgrade);
      for (const socket of sockets.clients) socket.terminate();
      sockets.close();
    });
  },
});

export default defineConfig({
  plugins: [react(), tailwindcss(), fixtureFeed()],
});
