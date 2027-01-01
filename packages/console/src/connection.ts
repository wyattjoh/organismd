import * as Schema from "effect/Schema";
import type { Deploys } from "./deploys.ts";
import type { LogTarget } from "./feed.ts";
import type { Metrics, MetricsTarget } from "./metrics.ts";
import {
  keepRecent,
  ServerMessage,
  type LogLine,
  type Snapshot,
  type Subscribe,
  type WatchDeploys,
  type WatchMetrics,
} from "./messages.ts";

/**
 * Browser feed state. Old data stays visible during a failed connection,
 * but connected becomes true only after a new validated snapshot arrives.
 */
export type ConnectionState = {
  snapshot: Snapshot | undefined;
  error: Error | undefined;
  connected: boolean;
  updatedAt: number;
  /**
   * The followed target's log lines, oldest first and within
   * `keepRecent`'s caps, once a logs frame for it arrived; `undefined`
   * while nothing is followed. `offset` counts the lines dropped from the
   * front since the view started over, so a line's position, `offset`
   * plus its index, stays the same as lines come and go.
   */
  logs: (LogTarget & { lines: readonly LogLine[]; offset: number }) | undefined;
  /**
   * The followed App's deploy history, once a frame for it arrived.
   */
  deploys: Omit<Deploys, "type"> | undefined;
  /**
   * The followed figures, once a frame for them arrived.
   */
  metrics: Omit<Metrics, "type"> | undefined;
};

/**
 * Owns a single reconnecting WebSocket for all subscribers. The transport
 * factory is injected to test disconnects, malformed frames and cleanup.
 * It also follows at most one App's (or Worker's) logs, one App's deploys and
 * one set of figures, asking again on every connection.
 */
export const createConnection = (open: () => WebSocket) => {
  let state: ConnectionState = {
    snapshot: undefined,
    error: undefined,
    connected: false,
    updatedAt: 0,
    logs: undefined,
    deploys: undefined,
    metrics: undefined,
  };
  const listeners = new Set<() => void>();
  let socket: WebSocket | undefined;
  let retryTimer: ReturnType<typeof setTimeout> | undefined;
  let deadline: ReturnType<typeof setTimeout> | undefined;
  let retry = 1_000;
  let followed: LogTarget | undefined;
  const isFollowed = ({ app, worker }: LogTarget) =>
    followed?.app === app && followed.worker === worker;

  const subscribeLogs = (target: WebSocket) => {
    if (target.readyState !== WebSocket.OPEN) return;
    const subscription: Subscribe = {
      type: "subscribe",
      app: followed?.app ?? null,
      worker: followed?.worker ?? null,
    };
    target.send(JSON.stringify(subscription));
  };

  // What is followed, and by how many, so that one follower leaving doesn't
  // end it for the others.
  type Followed<T> = { target: T; followers: number };
  let followedDeploys: Followed<string> | undefined;
  const watchDeploys = (target: WebSocket) => {
    if (target.readyState !== WebSocket.OPEN) return;
    const watch: WatchDeploys = { type: "deploys", app: followedDeploys?.target ?? null };
    target.send(JSON.stringify(watch));
  };

  let followedMetrics: Followed<MetricsTarget> | undefined;
  const isMeasured = ({ app, worker, range }: MetricsTarget) =>
    followedMetrics?.target.app === app &&
    followedMetrics.target.worker === worker &&
    followedMetrics.target.range === range;
  const watchMetrics = (target: WebSocket) => {
    if (target.readyState !== WebSocket.OPEN) return;
    const wanted = followedMetrics?.target;
    const watch: WatchMetrics = {
      type: "metrics",
      app: wanted?.app ?? null,
      worker: wanted?.worker ?? null,
      range: wanted?.range ?? "24h",
    };
    target.send(JSON.stringify(watch));
  };

  // Counts a follower of `followed`, and returns what ends its following:
  // `last` runs once the last one of the same selection has.
  const follower = <T>(
    followed: Followed<T>,
    current: () => Followed<T> | undefined,
    last: () => void,
  ) => {
    followed.followers++;
    let following = true;
    return () => {
      if (!following) return;
      following = false;
      followed.followers--;
      if (followed.followers === 0 && current() === followed) last();
    };
  };

  const update = (next: ConnectionState) => {
    state = next;
    for (const listener of listeners) listener();
  };
  // Figures shown are refreshed no more until a frame says otherwise.
  const failed = (message: string) =>
    update({
      ...state,
      connected: false,
      error: new Error(message),
      metrics: state.metrics?.state === "ready" ? { ...state.metrics, stale: true } : state.metrics,
    });
  const schedule = () => {
    if (listeners.size === 0 || retryTimer !== undefined) return;
    retryTimer = setTimeout(() => {
      retryTimer = undefined;
      connect();
    }, retry);
    retry = Math.min(retry * 2, 30_000);
  };
  const connect = () => {
    if (listeners.size === 0) return;
    let current: WebSocket;
    try {
      current = open();
    } catch {
      failed("Couldn't connect to Organism");
      schedule();
      return;
    }
    socket = current;
    const armDeadline = () => {
      clearTimeout(deadline);
      deadline = setTimeout(() => {
        if (socket !== current) return;
        failed("Organism connection timed out");
        current.close();
      }, 30_000);
    };
    armDeadline();
    current.onopen = () => {
      if (socket !== current) return;
      if (followed !== undefined) subscribeLogs(current);
      if (followedDeploys !== undefined) watchDeploys(current);
      if (followedMetrics !== undefined) watchMetrics(current);
    };
    current.onmessage = (event) => {
      if (socket !== current) return;
      try {
        const message = Schema.decodeUnknownSync(ServerMessage)(JSON.parse(event.data));
        armDeadline();
        if (message.type === "error") {
          failed(message.message);
          return;
        }
        if (message.type === "deploys") {
          const { app, state: read, deploys } = message;
          if (app !== followedDeploys?.target) return;
          update({ ...state, deploys: { app, state: read, deploys } });
          return;
        }
        if (message.type === "metrics") {
          const { type: _, ...frame } = message;
          if (!isMeasured(frame)) return;
          // Figures already shown outlast a failed read, or a wait for a turn,
          // as after a reconnect.
          const unread = frame.state === "failed" || frame.state === "waiting";
          if (unread && state.metrics?.state === "ready") {
            update({ ...state, metrics: { ...state.metrics, stale: true } });
            return;
          }
          update({ ...state, metrics: frame });
          return;
        }
        if (message.type === "logs") {
          const { app, worker } = message;
          if (!isFollowed({ app, worker })) return;
          const before = message.replace || state.logs === undefined ? undefined : state.logs;
          const lines = keepRecent(before?.lines ?? [], message.lines);
          const dropped = (before?.lines.length ?? 0) + message.lines.length - lines.length;
          const offset = (before?.offset ?? 0) + dropped;
          update({ ...state, logs: { app, worker, lines, offset } });
          return;
        }
        retry = 1_000;
        update({
          ...state,
          snapshot: message,
          connected: true,
          error: undefined,
          updatedAt: Date.now(),
        });
      } catch {
        failed("Invalid Organism update");
        current.close(1002, "Invalid update");
      }
    };
    current.onerror = () => {
      if (socket !== current) return;
      failed("Couldn't connect to Organism");
      current.close();
    };
    current.onclose = () => {
      if (socket !== current) return;
      clearTimeout(deadline);
      socket = undefined;
      failed("Organism connection lost");
      schedule();
    };
  };

  return {
    getSnapshot: () => state,
    /**
     * Follows `target`'s logs, only its Worker's and the Node's unless its
     * `worker` is `null`, in place of whatever was followed before; the
     * returned function stops, unless something else is followed by then.
     */
    followLogs(target: LogTarget) {
      if (!isFollowed(target)) {
        followed = target;
        update({ ...state, logs: undefined });
        if (socket !== undefined) subscribeLogs(socket);
      }
      return () => {
        if (!isFollowed(target)) return;
        followed = undefined;
        update({ ...state, logs: undefined });
        if (socket !== undefined) subscribeLogs(socket);
      };
    },
    /**
     * Follows `app`'s deploy history in place of any App before; the returned
     * function stops once every follower of it has called its own, unless
     * another App is followed by then.
     */
    followDeploys(app: string) {
      if (followedDeploys?.target !== app) {
        followedDeploys = { target: app, followers: 0 };
        update({ ...state, deploys: undefined });
        if (socket !== undefined) watchDeploys(socket);
      }
      return follower(
        followedDeploys,
        () => followedDeploys,
        () => {
          followedDeploys = undefined;
          update({ ...state, deploys: undefined });
          if (socket !== undefined) watchDeploys(socket);
        },
      );
    },
    /**
     * Follows the figures of `target` in place of any before; the returned
     * function stops once every follower of them has called its own, unless
     * others are followed by then.
     */
    followMetrics(target: MetricsTarget) {
      if (followedMetrics === undefined || !isMeasured(target)) {
        followedMetrics = { target, followers: 0 };
        update({ ...state, metrics: undefined });
        if (socket !== undefined) watchMetrics(socket);
      }
      return follower(
        followedMetrics,
        () => followedMetrics,
        () => {
          followedMetrics = undefined;
          update({ ...state, metrics: undefined });
          if (socket !== undefined) watchMetrics(socket);
        },
      );
    },
    subscribe(listener: () => void) {
      listeners.add(listener);
      if (listeners.size === 1) connect();
      return () => {
        listeners.delete(listener);
        if (listeners.size !== 0) return;
        clearTimeout(retryTimer);
        clearTimeout(deadline);
        retryTimer = undefined;
        const previous = socket;
        socket = undefined;
        previous?.close();
        state = { ...state, connected: false };
        retry = 1_000;
      };
    },
  };
};
