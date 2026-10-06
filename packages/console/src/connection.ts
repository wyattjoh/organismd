import * as Schema from "effect/Schema";
import { ServerMessage, type Snapshot } from "./messages.ts";

/**
 * Browser feed state. Old data stays visible during a failed connection,
 * but connected becomes true only after a new validated snapshot arrives.
 */
export type ConnectionState = {
  snapshot: Snapshot | undefined;
  error: Error | undefined;
  connected: boolean;
  updatedAt: number;
};

/**
 * Owns a single reconnecting WebSocket for all subscribers. The transport
 * factory is injected to test disconnects, malformed frames and cleanup.
 */
export const createConnection = (open: () => WebSocket) => {
  let state: ConnectionState = {
    snapshot: undefined,
    error: undefined,
    connected: false,
    updatedAt: 0,
  };
  const listeners = new Set<() => void>();
  let socket: WebSocket | undefined;
  let retryTimer: ReturnType<typeof setTimeout> | undefined;
  let deadline: ReturnType<typeof setTimeout> | undefined;
  let retry = 1_000;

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
    current.onmessage = (event) => {
      if (socket !== current) return;
      try {
        const message = Schema.decodeUnknownSync(ServerMessage)(JSON.parse(event.data));
        armDeadline();
        if (message.type === "error") {
          failed(message.message);
          return;
        }
        retry = 1_000;
        update({ snapshot: message, connected: true, error: undefined, updatedAt: Date.now() });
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
