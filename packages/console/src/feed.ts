import * as Effect from "effect/Effect";
import * as Option from "effect/Option";
import * as Schema from "effect/Schema";
import { publicAppWorkers, publicStatus, snapshotFrame } from "./api.ts";
import type { CommittedWorkers } from "./config.ts";
import { publicDeploys, type Deploys } from "./deploys.ts";
import {
  OVERSIZED,
  NO_RANGE,
  publicMetrics,
  readMetrics,
  type Metrics,
  type MetricsRange,
  type MetricsReading,
  type MetricsTarget,
} from "./metrics.ts";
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
  /**
   * organismd's `GET /apps/{name}/deploys` body, or `undefined` for a 404,
   * as an organismd without the route answers.
   */
  deploys: (app: string, signal: AbortSignal) => Promise<unknown>;
  /**
   * organismd's `GET /apps/{name}/metrics` body over `range`, or `undefined`
   * for a 404, as an organismd without the route answers.
   */
  metrics: (app: string, range: MetricsRange, signal: AbortSignal) => Promise<unknown>;
};

/**
 * The most upstream log streams the feed holds open at once, across every
 * viewer; a viewer follows one target at a time.
 */
export const MAX_LOG_FOLLOWS = 8;

/**
 * The most Apps and ranges whose figures the feed keeps read, across every
 * viewer; a viewer asking for another waits for one of them to end.
 */
export const MAX_METRICS_FOLLOWS = 8;

/**
 * The most answers the feed reads and reduces at once; further reads wait
 * their turn, those of 24 hours before longer ones. One, since each takes many
 * times its size in memory, and organismd answers a token one at a time: a
 * second would wait there, and be refused behind a slow one.
 */
export const MAX_METRICS_READS = 1;

/**
 * How often figures are read again while a viewer watches them.
 */
export const METRICS_EVERY_MS = 60_000;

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

// An App's history, read while any viewer wants it, and the frame last made
// of it.
type DeployFollow = {
  app: string;
  viewers: Set<Viewer>;
  marker: string | undefined;
  frame: string | undefined;
  controller: AbortController;
};

export const deploysFrame = (
  app: string,
  state: Deploys["state"],
  deploys: Deploys["deploys"] = [],
) => JSON.stringify({ type: "deploys", app, state, deploys } satisfies Deploys);

// What a read of an App's figures over a range last showed.
type MetricsRead =
  | { state: "ready"; reading: MetricsReading; readAt: number; stale?: boolean }
  | { state: "unsupported" }
  | { state: "waiting" }
  | { state: "no-range" }
  | { state: "oversized" }
  | { state: "failed" };

// An App's figures over a range, read while any viewer wants them.
type MetricsFollow = {
  app: string;
  range: MetricsRange;
  viewers: Set<Viewer>;
  read: MetricsRead | undefined;
  controller: AbortController;
  // Aborted to read again now rather than after the wait.
  again: AbortController;
};

const metricsKey = ({ app, range }: MetricsTarget) => JSON.stringify([app, range]);

/**
 * The frame answering `target` with `read`, its figures those of the target's
 * Worker.
 */
export const metricsFrame = ({ app, worker, range }: MetricsTarget, read: MetricsRead) =>
  JSON.stringify({
    type: "metrics",
    app,
    worker,
    range,
    state: read.state,
    metrics: read.state === "ready" ? publicMetrics(read.reading, worker) : null,
    readAt: read.state === "ready" ? read.readAt : null,
    stale: read.state === "ready" && read.stale === true,
  } satisfies Metrics);

// The one status figure no viewer sees, read only to know when to read a
// history again.
const decodeGenerations = Schema.decodeUnknownOption(
  Schema.Struct({
    apps: Schema.Array(
      Schema.Struct({
        name: Schema.String,
        lastDeployGeneration: Schema.optionalKey(Schema.NullOr(Schema.Number)),
      }),
    ),
  }),
);

// What moves when an App's history does: the generation of its newest entry,
// or before organismd reports one, its Version and Workers.
const deployMarker = (app: AppStatus, generation: number | null | undefined) =>
  typeof generation === "number"
    ? JSON.stringify(generation)
    : JSON.stringify([app.version, workerArtifacts(app.workers)]);

const decodeLine = Schema.decodeUnknownOption(LogLine);

// Waits `ms`, or less once `signal` aborts.
const pause = (ms: number, signal: AbortSignal) =>
  new Promise<void>((resolve) => {
    if (signal.aborted) return resolve();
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
 * and Worker, open only while a viewer subscribes to it. A viewer may also
 * want one App's deploy history: it is read once for all its viewers, and
 * again when the App's status says it moved. And one App's metrics: read once
 * per App and range for all viewers, reduced to each one's Worker, and again
 * every `metricsEveryMs` while watched.
 */
export const createFeed = (
  source: FeedSource,
  waitUntil: (work: Promise<void>) => void,
  logError: (error: unknown) => void,
  { metricsEveryMs = METRICS_EVERY_MS }: { metricsEveryMs?: number } = {},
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

  const deployFollows = new Map<string, DeployFollow>();
  // The App whose history each viewer wants.
  const watching = new Map<Viewer, string>();
  // Each App's marker in the latest snapshot.
  let markers = new Map<string, string>();
  // Histories asked for before the first snapshot.
  const pendingDeploys = new Map<Viewer, string>();

  const metricsFollows = new Map<string, MetricsFollow>();
  // The figures each viewer wants.
  const measuring = new Map<Viewer, MetricsTarget>();
  // Figures asked for before the first snapshot.
  const pendingMetrics = new Map<Viewer, MetricsTarget>();
  // Figures past MAX_METRICS_FOLLOWS, followed once there is room.
  const refused = new Map<Viewer, MetricsTarget>();

  const unmeasure = (viewer: Viewer) => {
    const target = measuring.get(viewer);
    if (target === undefined) return;
    measuring.delete(viewer);
    const key = metricsKey(target);
    const follow = metricsFollows.get(key);
    if (follow === undefined) return;
    follow.viewers.delete(viewer);
    if (follow.viewers.size !== 0) return;
    follow.controller.abort();
    metricsFollows.delete(key);
  };

  const unwatch = (viewer: Viewer) => {
    const app = watching.get(viewer);
    if (app === undefined) return;
    watching.delete(viewer);
    const follow = deployFollows.get(app);
    if (follow === undefined) return;
    follow.viewers.delete(viewer);
    if (follow.viewers.size !== 0) return;
    follow.controller.abort();
    deployFollows.delete(app);
  };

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
    unwatch(viewer);
    pendingDeploys.delete(viewer);
    unmeasure(viewer);
    pendingMetrics.delete(viewer);
    refused.delete(viewer);
    viewers.delete(viewer);
    admitRefused();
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

  const sendDeploys = (follow: DeployFollow, frame: string) => {
    follow.frame = frame;
    for (const viewer of follow.viewers) send(viewer, frame);
  };

  // Reads a history until organismd answers, backing off between failures.
  // Until one has been read, a failure says so, in words of the console's own.
  const readDeploys = async (follow: DeployFollow, signal: AbortSignal) => {
    const retry = backoff();
    while (!signal.aborted) {
      try {
        const raw = await source.deploys(follow.app, signal);
        if (signal.aborted) return;
        const frame =
          raw === undefined
            ? deploysFrame(follow.app, "unsupported")
            : deploysFrame(
                follow.app,
                "ready",
                await Effect.runPromise(publicDeploys(follow.app, raw), { signal }),
              );
        if (!signal.aborted) sendDeploys(follow, frame);
        return;
      } catch (error) {
        if (signal.aborted) return;
        logError(error);
        if (follow.frame === undefined) sendDeploys(follow, deploysFrame(follow.app, "failed"));
      }
      await retry.wait(signal);
    }
  };

  // Has a connected viewer receive `app`'s deploy history, in place of the
  // one before, or none with `null`. As with logs it waits for the first
  // snapshot, which must hold the App.
  const watchDeploys = (viewer: Viewer, app: string | null) => {
    if (!viewers.has(viewer)) return;
    pendingDeploys.delete(viewer);
    if (watching.get(viewer) !== app) unwatch(viewer);
    if (app === null) return;
    if (known === undefined) {
      pendingDeploys.set(viewer, app);
      return;
    }
    if (!known.has(app)) return;
    watching.set(viewer, app);
    const existing = deployFollows.get(app);
    if (existing !== undefined) {
      existing.viewers.add(viewer);
      if (existing.frame !== undefined) send(viewer, existing.frame);
      return;
    }
    const follow: DeployFollow = {
      app,
      viewers: new Set([viewer]),
      marker: markers.get(app),
      frame: undefined,
      controller: new AbortController(),
    };
    deployFollows.set(app, follow);
    waitUntil(readDeploys(follow, follow.controller.signal));
  };

  // Reads again the histories the latest snapshot says moved, and drops those
  // of Apps that went.
  const refreshDeploys = () => {
    for (const follow of deployFollows.values()) {
      const marker = markers.get(follow.app);
      if (marker === undefined) {
        for (const viewer of follow.viewers) unwatch(viewer);
      } else if (marker !== follow.marker) {
        follow.marker = marker;
        follow.controller.abort();
        follow.controller = new AbortController();
        waitUntil(readDeploys(follow, follow.controller.signal));
      }
    }
  };

  // Reads in turn, at most MAX_METRICS_READS at once: those of 24 hours, which
  // are quick, before longer ones, else in the order asked for. Only two of 24
  // hours go ahead of a longer one that waits, which they could else do for
  // good. A read that ends passes its slot to the next in line.
  let reading = 0;
  const day = new Set<() => void>();
  const longer = new Set<() => void>();
  // The reads of 24 hours that went ahead of a longer one now waiting.
  let passed = 0;
  // The reads that failed since one last answered.
  let failures = 0;
  const release = () => {
    const due = longer.size > 0 && (day.size === 0 || passed >= 2);
    const waiting = due ? longer : day;
    const [next] = waiting;
    if (next === undefined) return void reading--;
    passed = due || longer.size === 0 ? 0 : passed + 1;
    waiting.delete(next);
    next();
  };
  // Resolves `true` with a slot to release, or `false` once `signal` aborts.
  const slot = (signal: AbortSignal, waiting: Set<() => void>) => {
    // A free slot is taken at once, so the read starts with its request.
    if (reading < MAX_METRICS_READS) {
      reading++;
      return true;
    }
    return new Promise<boolean>((resolve) => {
      if (signal.aborted) return resolve(false);
      const leave = () => {
        waiting.delete(take);
        resolve(false);
      };
      const take = () => {
        signal.removeEventListener("abort", leave);
        resolve(true);
      };
      signal.addEventListener("abort", leave, { once: true });
      waiting.add(take);
    });
  };
  const turn = async <A>(
    signal: AbortSignal,
    range: MetricsRange,
    read: () => Promise<A>,
  ): Promise<A | undefined> => {
    const free = slot(signal, range === "24h" ? day : longer);
    if (free !== true && !(await free)) return undefined;
    try {
      return signal.aborted ? undefined : await read();
    } finally {
      release();
    }
  };

  const sendMetrics = (follow: MetricsFollow, read: MetricsRead) => {
    // Viewers of one Worker share a frame.
    const frames = new Map<string | null, string>();
    for (const viewer of follow.viewers) {
      const target = measuring.get(viewer);
      if (target === undefined) continue;
      const frame = frames.get(target.worker) ?? metricsFrame(target, read);
      frames.set(target.worker, frame);
      send(viewer, frame);
    }
  };

  // Reads an App's figures until no viewer wants them. A read that fails, or
  // is too slow, leaves the last figures, marked stale; until one has been
  // read, it says only that it failed.
  const runMetrics = async (follow: MetricsFollow) => {
    const { signal } = follow.controller;
    const retry = backoff();
    while (!signal.aborted) {
      try {
        const read = await turn(signal, follow.range, async (): Promise<MetricsRead> => {
          follow.again = new AbortController();
          const raw = await source.metrics(follow.app, follow.range, signal);
          if (raw === undefined) return { state: "unsupported" };
          if (raw === NO_RANGE) return { state: "no-range" };
          if (raw === OVERSIZED) return { state: "oversized" };
          const reading = await Effect.runPromise(readMetrics(follow.app, follow.range, raw), {
            signal,
          });
          return { state: "ready", reading, readAt: Date.now() };
        });
        if (read === undefined || signal.aborted) return;
        failures = 0;
        follow.read = read;
        sendMetrics(follow, read);
        retry.reset();
        await pause(metricsEveryMs, AbortSignal.any([signal, follow.again.signal]));
      } catch (error) {
        if (signal.aborted) return;
        logError(error);
        // Said once, not at every retry.
        const last = follow.read;
        if (last === undefined) {
          follow.read = { state: "failed" };
          sendMetrics(follow, follow.read);
        } else if (last.state === "ready" && !last.stale) {
          follow.read = { ...last, stale: true };
          sendMetrics(follow, follow.read);
        }
        // Reads that keep failing are all a viewer still waiting would hear
        // of for long, so it is told now.
        if (++failures >= 2) {
          for (const other of metricsFollows.values()) {
            if (other.read !== undefined) continue;
            other.read = { state: "failed" };
            sendMetrics(other, other.read);
          }
        }
        await retry.wait(AbortSignal.any([signal, follow.again.signal]));
      }
    }
  };

  // Has a connected viewer receive the figures of `target`, in place of any
  // before, or none with `null`. As with logs it waits for the first snapshot,
  // which must hold the App. Past MAX_METRICS_FOLLOWS it is told that it
  // waits, until another read ends.
  const watchMetrics = (viewer: Viewer, target: MetricsTarget | null) => {
    if (!viewers.has(viewer)) return;
    pendingMetrics.delete(viewer);
    refused.delete(viewer);
    const before = measuring.get(viewer);
    // Another Worker of the same App and range keeps the read going.
    if (before !== undefined && (target === null || metricsKey(before) !== metricsKey(target))) {
      unmeasure(viewer);
    }
    if (target !== null) {
      if (known === undefined) pendingMetrics.set(viewer, target);
      else if (!known.has(target.app)) unmeasure(viewer);
      else if (hasRoom(target)) measure(viewer, target);
      else {
        refused.set(viewer, target);
        send(viewer, metricsFrame(target, { state: "waiting" }));
      }
    }
    admitRefused();
  };

  const hasRoom = (target: MetricsTarget) =>
    metricsFollows.has(metricsKey(target)) || metricsFollows.size < MAX_METRICS_FOLLOWS;

  const admitRefused = () => {
    for (const [viewer, target] of refused) {
      if (!hasRoom(target)) continue;
      refused.delete(viewer);
      measure(viewer, target);
    }
  };

  // Joins `viewer` to the read of `target`'s figures, starting it if none runs.
  const measure = (viewer: Viewer, target: MetricsTarget) => {
    const key = metricsKey(target);
    const existing = metricsFollows.get(key);
    if (existing !== undefined) {
      measuring.set(viewer, target);
      existing.viewers.add(viewer);
      if (existing.read !== undefined) send(viewer, metricsFrame(target, existing.read));
      return;
    }
    measuring.set(viewer, target);
    const follow: MetricsFollow = {
      app: target.app,
      range: target.range,
      viewers: new Set([viewer]),
      read: undefined,
      controller: new AbortController(),
      again: new AbortController(),
    };
    metricsFollows.set(key, follow);
    waitUntil(runMetrics(follow));
  };

  // Stops reading the figures of Apps that went.
  const dropMetrics = () => {
    for (const [viewer, { app }] of refused) {
      if (!known?.has(app)) refused.delete(viewer);
    }
    for (const follow of metricsFollows.values()) {
      if (known?.has(follow.app)) continue;
      for (const viewer of follow.viewers) unmeasure(viewer);
    }
    admitRefused();
  };

  const run = async (active: AbortController) => {
    const retry = backoff();
    // The stream ended since the last snapshot.
    let lost = false;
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
          const generations = new Map(
            Option.getOrUndefined(decodeGenerations(raw))?.apps.map((app) => [
              app.name,
              app.lastDeployGeneration,
            ]),
          );
          markers = new Map(
            status.apps.map((app) => [app.name, deployMarker(app, generations.get(app.name))]),
          );
          latest = snapshotFrame(
            status,
            Object.fromEntries([...next].map(([app, value]) => [app, value.workers])),
          );
          broadcast(latest);
          retry.reset();
          for (const [viewer, target] of pending) subscribe(viewer, target);
          refreshDeploys();
          for (const [viewer, app] of pendingDeploys) watchDeploys(viewer, app);
          dropMetrics();
          // Figures read while organismd was away may be stale or failed.
          if (lost) for (const follow of metricsFollows.values()) follow.again.abort();
          lost = false;
          for (const [viewer, target] of pendingMetrics) watchMetrics(viewer, target);
        }, active.signal);
        if (!active.signal.aborted) throw new Error("Organism event stream ended");
      } catch (error) {
        if (active.signal.aborted) return;
        logError(error);
        latest = undefined;
        lost = true;
        // An upstream restart may reuse a Worker list but have different state.
        cache.clear();
        // It may also answer for a history it couldn't before.
        for (const follow of deployFollows.values()) follow.marker = undefined;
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
    watchDeploys,
    watchMetrics,
  };
};
