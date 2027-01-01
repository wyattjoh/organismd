import { existsSync, readFileSync } from "node:fs";
import tailwindcss from "@tailwindcss/vite";
import * as Effect from "effect/Effect";
import { defineConfig, type Plugin } from "vite";
import { WebSocketServer } from "ws";
import { publicAppWorkers, publicStatus, snapshotFrame } from "./src/api.ts";
import { publicDeploys } from "./src/deploys.ts";
import {
  fixtureCommittedWorkers,
  fixtureDeploys,
  fixtureLogLine,
  fixtureMetrics,
  fixtureNextDeploy,
  fixtureStatus,
} from "./src/fixture.ts";
import { deploysFrame, METRICS_EVERY_MS, metricsFrame, type LogTarget } from "./src/feed.ts";
import {
  decodeSubscribe,
  decodeWatchDeploys,
  decodeWatchMetrics,
  shownFor,
  type Snapshot,
} from "./src/messages.ts";
import { NO_RANGE, OVERSIZED, readMetrics, type MetricsTarget } from "./src/metrics.ts";
import { appHealth } from "./src/status.ts";

// A snapshot frame saved from a real console, shown when it exists, except in
// tests, with the fixtures in a state or shape its Apps may not have. Git
// ignores it: it names real Apps.
const SAVED = new URL("./.scratch/live.json", import.meta.url);
const savedSnapshot = (): Snapshot | undefined =>
  process.env.NODE_ENV !== "test" && existsSync(SAVED)
    ? JSON.parse(readFileSync(SAVED, "utf8"))
    : undefined;

/**
 * Serves the production WebSocket protocol from fixtures during vite dev,
 * so the SPA runs without organismd: snapshots, sample log lines for the App
 * a socket subscribes to, sample deploys for the one it asks about and sample
 * figures for the one it measures.
 */
const fixtureFeed = (): Plugin => ({
  name: "console-fixture-feed",
  configureServer(server) {
    const sockets = new WebSocketServer({ noServer: true });
    const snapshot = () => {
      const saved = savedSnapshot();
      const status = Effect.runSync(publicStatus(fixtureStatus));
      const workers = Object.fromEntries(
        status.apps.map((app) => {
          const committed = fixtureCommittedWorkers(app.name);
          return [
            app.name,
            committed === undefined ? null : Effect.runSync(publicAppWorkers(committed)),
          ];
        }),
      );
      if (saved === undefined) return snapshotFrame(status, workers);
      const samples = status.apps.filter(
        (app) => appHealth(app) !== "healthy" || app.workers.length > 1,
      );
      return snapshotFrame(
        { ...saved.status, apps: [...saved.status.apps, ...samples] },
        { ...workers, ...saved.workers },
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
    type Following = LogTarget & { next: number };
    const following = new Map<import("ws").WebSocket, Following>();
    // The next `count` sample lines `follow` shows, from its `next` on.
    const logs = (follow: Following, replace: boolean, count: number) => {
      const lines = [];
      const workers = savedSnapshot()?.workers[follow.app]?.workers;
      while (lines.length < count) {
        const line = fixtureLogLine(follow.app, follow.next++, 0, workers);
        if (shownFor(line, follow.worker)) lines.push(line);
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
    const deploys = (app: string, raw: unknown) =>
      raw === undefined
        ? deploysFrame(app, "unsupported")
        : deploysFrame(app, "ready", Effect.runSync(publicDeploys(app, raw)));
    // The timer each socket's next sample deploy waits on.
    const arriving = new Map<import("ws").WebSocket, ReturnType<typeof setTimeout>>();
    const watch = (socket: import("ws").WebSocket, app: string | null) => {
      clearTimeout(arriving.get(socket));
      arriving.delete(socket);
      if (app === null) return;
      const opened = Date.now();
      socket.send(deploys(app, fixtureDeploys(app, opened)));
      // One more deploy arrives while the page is open.
      if (app !== "sample") return;
      arriving.set(
        socket,
        setTimeout(
          () => socket.send(deploys(app, fixtureNextDeploy(app, opened, Date.now()))),
          4_000,
        ),
      );
    };
    // The figures each socket watches, sent again as often as production reads
    // them.
    const measuring = new Map<import("ws").WebSocket, MetricsTarget>();
    const figures = (target: MetricsTarget) => {
      const raw = fixtureMetrics(target.app, target.range, Date.now());
      if (raw === undefined) return metricsFrame(target, { state: "unsupported" });
      if (raw === NO_RANGE) return metricsFrame(target, { state: "no-range" });
      if (raw === OVERSIZED) return metricsFrame(target, { state: "oversized" });
      try {
        const reading = Effect.runSync(readMetrics(target.app, target.range, raw));
        return metricsFrame(target, { state: "ready", reading, readAt: Date.now() });
      } catch {
        return metricsFrame(target, { state: "failed" });
      }
    };
    sockets.on("connection", (socket) => {
      socket.send(snapshot());
      socket.on("message", (data) => {
        const wanted = decodeWatchDeploys(String(data));
        if (wanted !== undefined) {
          watch(socket, wanted.app);
          return;
        }
        const measured = decodeWatchMetrics(String(data));
        if (measured !== undefined) {
          const { app, worker, range } = measured;
          if (app === null) {
            measuring.delete(socket);
            return;
          }
          const target = { app, worker, range };
          measuring.set(socket, target);
          socket.send(figures(target));
          return;
        }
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
      socket.on("close", () => {
        following.delete(socket);
        measuring.delete(socket);
        watch(socket, null);
      });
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
    const metricsTimer = setInterval(() => {
      for (const [socket, target] of measuring) {
        if (socket.readyState === socket.OPEN) socket.send(figures(target));
      }
    }, METRICS_EVERY_MS);
    server.httpServer?.once("close", () => {
      clearInterval(metricsTimer);
      clearInterval(timer);
      clearInterval(logTimer);
      server.httpServer?.off("upgrade", upgrade);
      for (const socket of sockets.clients) socket.terminate();
      sockets.close();
    });
  },
});

export default defineConfig({
  plugins: [tailwindcss(), fixtureFeed()],
});
