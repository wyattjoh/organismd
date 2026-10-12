import * as Effect from "effect/Effect";
import { publicAppWorkers, publicStatus, snapshotFrame } from "./api.ts";
import type { CommittedWorkers } from "./config.ts";
import { sameArtifacts, workerArtifacts, type AppStatus } from "./status.ts";
import type { FeedError, Snapshot } from "./messages.ts";

/**
 * A viewer transport; the Durable Object owns the actual WebSocket.
 */
export type Viewer = {
  send: (message: string) => void;
  close: (code: number, reason: string) => void;
};

/**
 * The upstream stream and Workers lookup, injectable for fixture-free tests.
 */
export type FeedSource = {
  watch: (onStatus: (raw: unknown) => Promise<void>, signal: AbortSignal) => Promise<void>;
  workers: (app: string, signal: AbortSignal) => Promise<CommittedWorkers | undefined>;
};

const failure = JSON.stringify({
  type: "error",
  message: "Couldn't reach Organism",
} satisfies FeedError);

// An App's public Workers, kept until its Worker list or deleting state
// changes.
type CachedWorkers = {
  key: string;
  workers: Snapshot["workers"][string];
};

// What an App's public Workers depend on: its Workers' Artifacts in deploy
// order, and whether it is deleting. Its Version can't tell, since a Commit
// changing only a member other than the anchor may leave the served Version
// unchanged.
const cacheKey = (app: AppStatus) => JSON.stringify([workerArtifacts(app.workers), app.deleting]);

// Whether organismd answered the Workers this status snapshot lists.
const sameWorkers = (committed: CommittedWorkers, app: AppStatus) =>
  committed.app === app.name &&
  sameArtifacts(committed.workers, app.workers) &&
  committed.workers.every(
    (worker, index) =>
      worker.script === app.workers[index]?.script && worker.role === app.workers[index]?.role,
  );

/**
 * Fans one upstream event connection out to every viewer. Retains only
 * public data, refreshes configs when a Worker list changes, and disconnects the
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
  let cache = new Map<string, CachedWorkers>();
  let controller: AbortController | undefined;

  const remove = (viewer: Viewer) => {
    viewers.delete(viewer);
    if (viewers.size !== 0) return;
    controller?.abort();
    controller = undefined;
    latest = undefined;
    cache.clear();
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
          const next = new Map<string, CachedWorkers>();
          for (const app of status.apps) {
            const key = cacheKey(app);
            const cached = cache.get(app.name);
            if (cached?.key === key) {
              next.set(app.name, cached);
              continue;
            }
            const live = app.workers.length > 0 && !app.deleting;
            const committed = live ? await source.workers(app.name, active.signal) : undefined;
            // A Commit or delete may have overtaken this status snapshot.
            // Reconnect for a current snapshot instead of caching mismatched data.
            // This deliberately compares the Worker list, not the Version: the
            // frame's `version` comes from the `/workers` body itself, and a
            // Commit changing only a member other than the anchor may keep the
            // Version.
            if (live && (committed === undefined || !sameWorkers(committed, app))) {
              throw new Error("App changed while collecting its config");
            }
            const workers =
              committed === undefined
                ? null
                : await Effect.runPromise(publicAppWorkers(committed), { signal: active.signal });
            next.set(app.name, { key, workers });
          }
          if (active.signal.aborted) return;
          cache = next;
          latest = snapshotFrame(
            status,
            Object.fromEntries([...next].map(([app, value]) => [app, value.workers])),
          );
          broadcast(latest);
          retry = 1_000;
        }, active.signal);
        if (!active.signal.aborted) throw new Error("Organism event stream ended");
      } catch (error) {
        if (active.signal.aborted) return;
        logError(error);
        latest = undefined;
        // An upstream restart may reuse a Worker list but have different state.
        cache.clear();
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
