import * as Effect from "effect/Effect";
import { publicAppConfig, publicStatus } from "./api.ts";
import type { CommittedConfig } from "./config.ts";
import type { Snapshot } from "./messages.ts";

/**
 * A viewer transport; the Durable Object owns the actual WebSocket.
 */
export type Viewer = {
  send: (message: string) => void;
  close: (code: number, reason: string) => void;
};

/**
 * The upstream stream and config lookup, injectable for fixture-free tests.
 */
export type FeedSource = {
  watch: (onStatus: (raw: unknown) => Promise<void>, signal: AbortSignal) => Promise<void>;
  config: (app: string, signal: AbortSignal) => Promise<CommittedConfig | undefined>;
};

const failure = JSON.stringify({ type: "error", message: "Couldn't reach Organism" });

/**
 * Fans one upstream event connection out to every viewer. Retains only
 * public data, refreshes configs on Version changes, and disconnects the
 * upstream when the last viewer leaves. Each reconnect receives a full
 * snapshot, so neither side needs a replay cursor.
 */
export const createFeed = (
  source: FeedSource,
  waitUntil: (work: Promise<void>) => void,
  logError: (error: unknown) => void,
) => {
  const viewers = new Set<Viewer>();
  let latest: string | undefined;
  let configs = new Map<
    string,
    { version: string | null; deleting: boolean; config: Snapshot["configs"][string] }
  >();
  let controller: AbortController | undefined;

  const remove = (viewer: Viewer) => {
    viewers.delete(viewer);
    if (viewers.size !== 0) return;
    controller?.abort();
    controller = undefined;
    latest = undefined;
    configs.clear();
  };

  const send = (viewer: Viewer, message: string) => {
    try {
      viewer.send(message);
    } catch {
      remove(viewer);
      try {
        viewer.close(1011, "Connection failed");
      } catch {
        // The transport may already be gone.
      }
    }
  };

  const broadcast = (message: string) => {
    for (const viewer of viewers) send(viewer, message);
  };

  const run = async (active: AbortController) => {
    let retry = 1_000;
    while (!active.signal.aborted) {
      try {
        await source.watch(async (raw) => {
          const status = await Effect.runPromise(publicStatus(raw), { signal: active.signal });
          const next = new Map<
            string,
            { version: string | null; deleting: boolean; config: Snapshot["configs"][string] }
          >();
          for (const app of status.apps) {
            const cached = configs.get(app.name);
            if (cached?.version === app.version && cached.deleting === app.deleting) {
              next.set(app.name, cached);
              continue;
            }
            const committed =
              app.version === null || app.deleting
                ? undefined
                : await source.config(app.name, active.signal);
            // A Commit or delete may have overtaken this status snapshot.
            // Reconnect for a current snapshot instead of caching mismatched data.
            if (
              app.version !== null &&
              !app.deleting &&
              (committed === undefined ||
                committed.version !== app.version ||
                committed.app !== app.name)
            ) {
              throw new Error("App changed while collecting its config");
            }
            const config =
              committed === undefined
                ? null
                : await Effect.runPromise(publicAppConfig(committed), { signal: active.signal });
            next.set(app.name, { version: app.version, deleting: app.deleting, config });
          }
          if (active.signal.aborted) return;
          configs = next;
          latest = JSON.stringify({
            type: "snapshot",
            status,
            configs: Object.fromEntries([...next].map(([app, value]) => [app, value.config])),
          } satisfies Snapshot);
          broadcast(latest);
          retry = 1_000;
        }, active.signal);
        if (!active.signal.aborted) throw new Error("Organism event stream ended");
      } catch (error) {
        if (active.signal.aborted) return;
        logError(error);
        latest = undefined;
        // An upstream restart may reuse a Version but have different state.
        configs.clear();
        broadcast(failure);
      }
      if (active.signal.aborted) return;
      await new Promise<void>((resolve) => {
        const done = () => {
          clearTimeout(timer);
          active.signal.removeEventListener("abort", done);
          resolve();
        };
        const timer = setTimeout(done, retry);
        active.signal.addEventListener("abort", done, { once: true });
      });
      retry = Math.min(retry * 2, 30_000);
    }
  };

  return {
    add(viewer: Viewer) {
      viewers.add(viewer);
      if (latest !== undefined) send(viewer, latest);
      if (controller !== undefined || viewers.size === 0) return;
      controller = new AbortController();
      waitUntil(run(controller));
    },
    remove,
  };
};
