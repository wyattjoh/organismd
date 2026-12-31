import * as Effect from "effect/Effect";
import * as Schema from "effect/Schema";
import { publicAppWorkers, publicStatus, snapshotFrame } from "./api.ts";
import type { CommittedWorkers } from "./config.ts";
import { sameArtifacts, workerArtifacts, type AppStatus } from "./status.ts";
import { keepRecent, LogLine, type FeedError, type Logs, type Snapshot } from "./messages.ts";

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
  /**
   * Follows `target`'s log stream, its backlog then live lines: `onOpen`
   * once organismd answers, then `onLines` with the lines of each chunk
   * read. Resolves `ended` when the stream ends, and `gone` when organismd
   * has no such App or Worker (404), which no retry changes.
   */
  logs: (
    target: LogTarget,
    handlers: { onOpen: () => void; onLines: (raw: readonly unknown[]) => void },
    signal: AbortSignal,
  ) => Promise<"ended" | "gone">;
};

/**
 * The most upstream log streams the feed holds open at once, across every
 * viewer; a viewer follows one target at a time.
 */
export const MAX_LOG_FOLLOWS = 8;

const failure = JSON.stringify({
  type: "error",
  message: "Couldn't reach Organism",
} satisfies FeedError);

/**
 * What a viewer follows: an App's logs, all of them or one Worker's and
 * the Node's.
 */
export type LogTarget = { app: string; worker: string | null };

const targetKey = ({ app, worker }: LogTarget) => JSON.stringify([app, worker]);

// One upstream log stream, open while any viewer subscribes to its target,
// and the lines it has read since it last connected.
type LogFollow = {
  target: LogTarget;
  viewers: Set<Viewer>;
  lines: LogLine[];
  controller: AbortController;
};

const logsFrame = ({ app, worker }: LogTarget, replace: boolean, lines: readonly LogLine[]) =>
  JSON.stringify({ type: "logs", app, worker, replace, lines } satisfies Logs);

const decodeLine = Schema.decodeUnknownOption(LogLine);

// Waits `ms`, or less once `signal` aborts.
const pause = (ms: number, signal: AbortSignal) =>
  new Promise<void>((resolve) => {
    const done = () => {
      clearTimeout(timer);
      signal.removeEventListener("abort", done);
      resolve();
    };
    const timer = setTimeout(done, ms);
    signal.addEventListener("abort", done, { once: true });
  });

// A reconnect delay from 1 s, doubling to 30 s, until reset.
const backoff = () => {
  let delay = 1_000;
  return {
    reset: () => {
      delay = 1_000;
    },
    wait: async (signal: AbortSignal) => {
      await pause(delay, signal);
      delay = Math.min(delay * 2, 30_000);
    },
  };
};

// An App's public Workers, kept until its Worker list or deleting state
// changes.
type CachedWorkers = {
  key: string;
  workers: Snapshot["workers"][string];
};

// What an App's public Workers depend on: its Workers' Artifacts in deploy
// order, and whether it is deleting. Its Version can't tell, since a Commit
// changing only a member other than the primary Worker may leave the served Version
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
 * snapshot, so neither side needs a replay cursor. Likewise each viewer may
 * follow one App's logs, or one Worker's: one upstream log stream per App
 * and Worker, open only while a viewer subscribes to it.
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
  const follows = new Map<string, LogFollow>();
  const subscriptions = new Map<Viewer, string>();
  // Each App's Worker scripts in the latest snapshot, the only targets a
  // viewer may follow; `undefined` before the first.
  let known: Map<string, Set<string>> | undefined;
  // Subscriptions sent before the first snapshot, checked once it arrives.
  const pending = new Map<Viewer, LogTarget>();

  const unsubscribe = (viewer: Viewer) => {
    const key = subscriptions.get(viewer);
    if (key === undefined) return;
    subscriptions.delete(viewer);
    const follow = follows.get(key);
    if (follow === undefined) return;
    follow.viewers.delete(viewer);
    if (follow.viewers.size !== 0) return;
    follow.controller.abort();
    follows.delete(key);
  };

  const remove = (viewer: Viewer) => {
    unsubscribe(viewer);
    pending.delete(viewer);
    viewers.delete(viewer);
    if (viewers.size !== 0) return;
    controller?.abort();
    controller = undefined;
    latest = undefined;
    known = undefined;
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

  const broadcastLogs = (follow: LogFollow, message: string) => {
    for (const viewer of follow.viewers) send(viewer, message);
  };

  // Forgets `follow`, whose App or Worker is gone, so a viewer subscribing
  // again starts a new stream; its viewers keep the lines they have.
  const forget = (follow: LogFollow) => {
    const key = targetKey(follow.target);
    if (follows.get(key) === follow) follows.delete(key);
    for (const viewer of follow.viewers) {
      if (subscriptions.get(viewer) === key) subscriptions.delete(viewer);
    }
    follow.controller.abort();
  };

  // Follows a target's log stream until its last viewer leaves or it is
  // gone, reconnecting with a backoff. Each reconnect starts the viewers'
  // view over once the stream is open again, since it begins again with
  // its backlog.
  const runLogs = async (follow: LogFollow) => {
    const { signal } = follow.controller;
    const retry = backoff();
    let opened = false;
    while (!signal.aborted) {
      try {
        const outcome = await source.logs(
          follow.target,
          {
            onOpen: () => {
              if (signal.aborted) return;
              if (opened) {
                follow.lines = [];
                broadcastLogs(follow, logsFrame(follow.target, true, []));
              }
              opened = true;
              retry.reset();
            },
            onLines: (raw) => {
              if (signal.aborted) return;
              const lines = raw.flatMap((line) => {
                const decoded = decodeLine(line);
                return decoded._tag === "Some" ? [decoded.value] : [];
              });
              if (lines.length === 0) return;
              follow.lines = keepRecent(follow.lines, lines);
              broadcastLogs(follow, logsFrame(follow.target, false, lines));
            },
          },
          signal,
        );
        if (outcome === "gone") {
          forget(follow);
          return;
        }
      } catch (error) {
        if (signal.aborted) return;
        logError(error);
      }
      if (signal.aborted) return;
      await retry.wait(signal);
    }
  };

  // Has a connected viewer follow `target`'s logs, in place of whatever it
  // followed before, or nothing with `null`. Before the first snapshot it
  // waits for one; then `target` must name an App and Worker the snapshot
  // holds, and a new upstream stream must fit under MAX_LOG_FOLLOWS, or the
  // viewer follows nothing. It first receives the lines kept so far, as a
  // frame that starts its view over.
  const subscribe = (viewer: Viewer, target: LogTarget | null) => {
    if (!viewers.has(viewer)) return;
    pending.delete(viewer);
    const key = target === null ? undefined : targetKey(target);
    if (subscriptions.get(viewer) !== key) unsubscribe(viewer);
    if (target === null || key === undefined) return;
    if (known === undefined) {
      pending.set(viewer, target);
      return;
    }
    const scripts = known.get(target.app);
    if (scripts === undefined || (target.worker !== null && !scripts.has(target.worker))) return;
    const existing = follows.get(key);
    if (existing !== undefined) {
      subscriptions.set(viewer, key);
      existing.viewers.add(viewer);
      send(viewer, logsFrame(target, true, existing.lines));
      return;
    }
    if (follows.size >= MAX_LOG_FOLLOWS) return;
    subscriptions.set(viewer, key);
    const follow: LogFollow = {
      target,
      viewers: new Set([viewer]),
      lines: [],
      controller: new AbortController(),
    };
    follows.set(key, follow);
    send(viewer, logsFrame(target, true, []));
    waitUntil(runLogs(follow));
  };

  const run = async (active: AbortController) => {
    const retry = backoff();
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
            // Commit changing only a member other than the primary Worker may keep the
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
          known = new Map(
            status.apps.map((app) => [app.name, new Set(app.workers.map(({ script }) => script))]),
          );
          latest = snapshotFrame(
            status,
            Object.fromEntries([...next].map(([app, value]) => [app, value.workers])),
          );
          broadcast(latest);
          retry.reset();
          for (const [viewer, target] of pending) subscribe(viewer, target);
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
      await retry.wait(active.signal);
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
    subscribe,
  };
};
