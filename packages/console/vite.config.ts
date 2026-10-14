import tailwindcss from "@tailwindcss/vite";
import react from "@vitejs/plugin-react";
import * as Effect from "effect/Effect";
import { defineConfig, type Plugin } from "vite";
import { WebSocketServer } from "ws";
import { publicAppWorkers, publicStatus, snapshotFrame } from "./src/api.ts";
import { fixtureCommittedWorkers, fixtureLogLine, fixtureStatus } from "./src/fixture.ts";
import { decodeSubscribe } from "./src/messages.ts";

/**
 * Serves the production WebSocket protocol from fixtures during vite dev,
 * so the SPA runs without celld or organismd: snapshots, and sample log
 * lines for the App a socket subscribes to.
 */
const fixtureFeed = (): Plugin => ({
  name: "console-fixture-feed",
  configureServer(server) {
    const sockets = new WebSocketServer({ noServer: true });
    const snapshot = () => {
      const status = Effect.runSync(publicStatus(fixtureStatus));
      return snapshotFrame(
        status,
        Object.fromEntries(
          status.apps.map((app) => {
            const committed = fixtureCommittedWorkers(app.name);
            return [
              app.name,
              committed === undefined ? null : Effect.runSync(publicAppWorkers(committed)),
            ];
          }),
        ),
      );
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
    // The App each socket follows, and how many sample lines it has had.
    const following = new Map<import("ws").WebSocket, { app: string; sent: number }>();
    const logs = (app: string, replace: boolean, from: number, count: number) =>
      JSON.stringify({
        type: "logs",
        app,
        replace,
        lines: Array.from({ length: count }, (_, index) =>
          fixtureLogLine(app, from + index, Date.now() - (count - index) * 1_000),
        ),
      });
    sockets.on("connection", (socket) => {
      socket.send(snapshot());
      socket.on("message", (data) => {
        const subscription = decodeSubscribe(String(data));
        if (subscription === undefined) {
          socket.close(1008, "Read-only feed");
          return;
        }
        if (subscription.app === null) {
          following.delete(socket);
          return;
        }
        following.set(socket, { app: subscription.app, sent: 12 });
        socket.send(logs(subscription.app, true, 0, 12));
      });
      socket.on("close", () => following.delete(socket));
      socket.on("error", () => socket.terminate());
    });
    const timer = setInterval(() => {
      if (sockets.clients.size === 0) return;
      const message = snapshot();
      for (const socket of sockets.clients) {
        if (socket.readyState === socket.OPEN) socket.send(message);
      }
    }, 5_000);
    const logTimer = setInterval(() => {
      for (const [socket, follow] of following) {
        if (socket.readyState !== socket.OPEN) continue;
        socket.send(logs(follow.app, false, follow.sent, 1));
        follow.sent++;
      }
    }, 1_500);
    server.httpServer?.once("close", () => {
      clearInterval(timer);
      clearInterval(logTimer);
      server.httpServer?.off("upgrade", upgrade);
      for (const socket of sockets.clients) socket.terminate();
      sockets.close();
    });
  },
});

export default defineConfig({
  plugins: [react(), tailwindcss(), fixtureFeed()],
});
