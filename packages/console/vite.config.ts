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
    // What each socket follows, and the next sample line to consider.
    type Following = { app: string; worker: string | null; next: number };
    const following = new Map<import("ws").WebSocket, Following>();
    // The next `count` sample lines `follow` shows, from its `next` on.
    const logs = (follow: Following, replace: boolean, count: number) => {
      const lines = [];
      while (lines.length < count) {
        const line = fixtureLogLine(follow.app, follow.next++, 0);
        if (follow.worker === null || line.worker === null || line.worker === follow.worker) {
          lines.push(line);
        }
      }
      const now = Date.now();
      return JSON.stringify({
        type: "logs",
        app: follow.app,
        worker: follow.worker,
        replace,
        lines: lines.map((line, index) => ({ ...line, ts: now - (count - index) * 1_000 })),
      });
    };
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
        const follow = { app: subscription.app, worker: subscription.worker, next: 0 };
        following.set(socket, follow);
        socket.send(logs(follow, true, 12));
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
        socket.send(logs(follow, false, 1));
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
