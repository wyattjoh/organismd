import * as Cloudflare from "@alchemy.run/cloudflare";
import * as Effect from "effect/Effect";
import * as FetchHttpClient from "effect/http/FetchHttpClient";
import * as HttpClient from "effect/http/HttpClient";
import { createFeed, type Viewer } from "./feed.ts";
import {
  decodeSubscribe,
  decodeWatchDeploys,
  decodeWatchMetrics,
  type Subscribe,
  type WatchDeploys,
  type WatchMetrics,
} from "./messages.ts";
import { Organism } from "./organism.ts";

// What a viewer's subscribe frame asks to follow, if anything.
const target = ({ app, worker }: Subscribe) => (app === null ? null : { app, worker });

// What a viewer's metrics frame asks to follow, if anything.
const figures = ({ app, worker, range }: WatchMetrics) =>
  app === null ? null : { app, worker, range };

// What a socket asked for last of each, kept through hibernation.
type Attachment = { logs?: Subscribe; deploys?: WatchDeploys; metrics?: WatchMetrics };

const attached = (socket: Cloudflare.WebSocket) =>
  (socket.deserializeAttachment() ?? {}) as Attachment;

/**
 * The console App's singleton live feed: one authenticated organismd
 * stream, public snapshots, and every viewer's WebSocket.
 */
export default class ConsoleLive extends Cloudflare.DurableObject<ConsoleLive>()(
  "ConsoleLive",
  Effect.gen(function* () {
    const state = yield* Cloudflare.DurableObjectState;
    const organism = yield* Organism;
    return Effect.gen(function* () {
      // Detached work needs this instance's runtime config provider as well
      // as its HTTP client, rather than the deploy machine's environment.
      const context = yield* Effect.context<HttpClient.HttpClient>();
      const feed = createFeed(
        {
          watch: (onStatus, signal) =>
            Effect.runPromise(
              organism
                .watch((raw) => Effect.tryPromise(() => onStatus(raw)))
                .pipe(Effect.provide(context)),
              { signal },
            ),
          workers: (app, signal) =>
            Effect.runPromise(organism.workers(app).pipe(Effect.provide(context)), { signal }),
          logs: (target, { onOpen, onLines }, signal) =>
            Effect.runPromise(
              organism
                .logs(target, Effect.sync(onOpen), (lines) => Effect.sync(() => onLines(lines)))
                .pipe(Effect.provide(context)),
              { signal },
            ),
          deploys: (app, signal) =>
            Effect.runPromise(organism.deploys(app).pipe(Effect.provide(context)), { signal }),
          metrics: (app, range, signal) =>
            Effect.runPromise(organism.metrics(app, range).pipe(Effect.provide(context)), {
              signal,
            }),
        },
        (work) => state.raw.waitUntil(work),
        (error) => console.error("Console event stream failed", error),
      );
      const viewers = new Map<Cloudflare.RawWebSocket, Viewer>();
      const add = (socket: Cloudflare.WebSocket) => {
        const viewer: Viewer = {
          send: (message) => socket.ws.send(message),
          close: (code, reason) => socket.ws.close(code, reason),
        };
        viewers.set(socket.ws, viewer);
        feed.add(viewer);
      };
      const remove = (socket: Cloudflare.WebSocket) => {
        const viewer = viewers.get(socket.ws);
        if (viewer === undefined) return;
        viewers.delete(socket.ws);
        feed.remove(viewer);
      };
      // A reconstructed instance must reconnect its upstream even when
      // the browser sockets survived hibernation, and what each socket asked
      // for, kept as its attachment, with it.
      for (const socket of yield* state.getWebSockets()) {
        add(socket);
        const viewer = viewers.get(socket.ws);
        if (viewer === undefined) continue;
        const subscription = decodeSubscribe(attached(socket).logs);
        if (subscription !== undefined) feed.subscribe(viewer, target(subscription));
        const watch = decodeWatchDeploys(attached(socket).deploys);
        if (watch !== undefined) feed.watchDeploys(viewer, watch.app);
        const metrics = decodeWatchMetrics(attached(socket).metrics);
        if (metrics !== undefined) feed.watchMetrics(viewer, figures(metrics));
      }
      return {
        fetch: Effect.gen(function* () {
          const [response, socket] = yield* Cloudflare.upgrade();
          add(socket);
          return response;
        }),
        webSocketMessage: (socket: Cloudflare.WebSocket, message: string | ArrayBuffer) =>
          Effect.sync(() => {
            // The only frames a viewer may send pick the App whose logs,
            // deploys or metrics it wants; clients cannot invoke daemon
            // operations.
            const subscription = decodeSubscribe(message);
            const watch = decodeWatchDeploys(message);
            const metrics = decodeWatchMetrics(message);
            const viewer = viewers.get(socket.ws);
            if (viewer !== undefined && subscription !== undefined) {
              socket.serializeAttachment({ ...attached(socket), logs: subscription });
              feed.subscribe(viewer, target(subscription));
              return;
            }
            if (viewer !== undefined && watch !== undefined) {
              socket.serializeAttachment({ ...attached(socket), deploys: watch });
              feed.watchDeploys(viewer, watch.app);
              return;
            }
            if (viewer !== undefined && metrics !== undefined) {
              socket.serializeAttachment({ ...attached(socket), metrics });
              feed.watchMetrics(viewer, figures(metrics));
              return;
            }
            socket.ws.close(1008, "Read-only feed");
            remove(socket);
          }),
        webSocketClose: (socket: Cloudflare.WebSocket) =>
          Effect.sync(() => {
            remove(socket);
            socket.ws.close(1000, "Disconnected");
          }),
        webSocketError: (socket: Cloudflare.WebSocket) => Effect.sync(() => remove(socket)),
      };
    }).pipe(Effect.provide(FetchHttpClient.layer));
  }),
) {}
