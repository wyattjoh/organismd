import * as Cloudflare from "alchemy/Cloudflare";
import * as Effect from "effect/Effect";
import * as FetchHttpClient from "effect/unstable/http/FetchHttpClient";
import * as HttpClient from "effect/unstable/http/HttpClient";
import { createFeed, type Viewer } from "./feed.ts";
import { Organism } from "./organism.ts";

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
          config: (app, signal) =>
            Effect.runPromise(organism.config(app).pipe(Effect.provide(context)), { signal }),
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
      // the browser sockets survived hibernation.
      for (const socket of yield* state.getWebSockets()) add(socket);
      return {
        fetch: Effect.gen(function* () {
          const [response, socket] = yield* Cloudflare.upgrade();
          add(socket);
          return response;
        }),
        webSocketMessage: (socket: Cloudflare.WebSocket) =>
          Effect.sync(() => {
            // This feed is read-only; clients cannot invoke daemon operations.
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
