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
   * The followed App's log lines, oldest first, once a logs frame for it
   * arrived; `undefined` while no App is followed.
   */
  logs: { app: string; lines: readonly LogLine[] } | undefined;
};

/**
 * Owns a single reconnecting WebSocket for all subscribers. The transport
 * factory is injected to test disconnects, malformed frames and cleanup.
 * It also follows at most one App's logs, subscribing on every connection.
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
  let followed: string | undefined;

  const subscribeLogs = (target: WebSocket) => {
    if (target.readyState !== WebSocket.OPEN) return;
    target.send(JSON.stringify({ type: "subscribe", app: followed ?? null } satisfies Subscribe));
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
          if (message.app !== followed) return;
          const before = message.replace ? [] : (state.logs?.lines ?? []);
          const lines = [...before, ...message.lines].slice(-MAX_LOG_LINES);
          update({ ...state, logs: { app: message.app, lines } });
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
     * Follows `app`'s logs in place of any App before; the returned function
     * stops, unless another App is followed by then.
     */
    followLogs(app: string) {
      if (followed !== app) {
        followed = app;
        update({ ...state, logs: undefined });
        if (socket !== undefined) subscribeLogs(socket);
      }
      return () => {
        if (followed !== app) return;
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
