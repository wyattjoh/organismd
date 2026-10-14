import * as Schema from "effect/Schema";
import { ServerMessage, type LogLine, type Snapshot, type Subscribe } from "./messages.ts";

/**
 * The most log lines the browser keeps for the followed App.
 */
export const MAX_LOG_LINES = 1_000;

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
   * The followed App's log lines (one Worker's and the Node's, when a
   * Worker is followed), oldest first, once a logs frame for it arrived;
   * `undefined` while nothing is followed.
   */
  logs: { app: string; worker: string | null; lines: readonly LogLine[] } | undefined;
};

/**
 * Owns a single reconnecting WebSocket for all subscribers. The transport
 * factory is injected to test disconnects, malformed frames and cleanup.
 * It also follows at most one App's (or Worker's) logs, subscribing on
 * every connection.
 */
export const createConnection = (open: () => WebSocket) => {
  let state: ConnectionState = {
    snapshot: undefined,
    error: undefined,
    connected: false,
    updatedAt: 0,
    logs: undefined,
  };
  const listeners = new Set<() => void>();
  let socket: WebSocket | undefined;
  let retryTimer: ReturnType<typeof setTimeout> | undefined;
  let deadline: ReturnType<typeof setTimeout> | undefined;
  let retry = 1_000;
  let followed: { app: string; worker: string | null } | undefined;
  const isFollowed = (app: string, worker: string | null) =>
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

  const update = (next: ConnectionState) => {
    state = next;
    for (const listener of listeners) listener();
  };
  const failed = (message: string) =>
    update({ ...state, connected: false, error: new Error(message) });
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
      if (socket !== current || followed === undefined) return;
      subscribeLogs(current);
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
        if (message.type === "logs") {
          if (!isFollowed(message.app, message.worker)) return;
          const before = message.replace ? [] : (state.logs?.lines ?? []);
          const lines = [...before, ...message.lines].slice(-MAX_LOG_LINES);
          update({ ...state, logs: { app: message.app, worker: message.worker, lines } });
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
     * Follows `app`'s logs, only `worker`'s and the Node's unless it is
     * `null`, in place of whatever was followed before; the returned
     * function stops, unless something else is followed by then.
     */
    followLogs(app: string, worker: string | null) {
      if (!isFollowed(app, worker)) {
        followed = { app, worker };
        update({ ...state, logs: undefined });
        if (socket !== undefined) subscribeLogs(socket);
      }
      return () => {
        if (!isFollowed(app, worker)) return;
        followed = undefined;
        update({ ...state, logs: undefined });
        if (socket !== undefined) subscribeLogs(socket);
      };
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
