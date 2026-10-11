import { useSyncExternalStore } from "react";
import { createConnection } from "./connection.ts";
import type { AppWorkers } from "./config.ts";
import type { AppStatus, Status } from "./status.ts";

const connection = createConnection(() => {
  const url = new URL("/api/live", window.location.href);
  url.protocol = url.protocol === "https:" ? "wss:" : "ws:";
  return new WebSocket(url);
});

const useConnection = () => useSyncExternalStore(connection.subscribe, connection.getSnapshot);

/**
 * Data from the live snapshot: pending until the first snapshot, failed
 * while there is none and the connection failed, else the data.
 */
export type DataState<T> =
  | { isPending: true; isError: false; data: undefined; error: undefined }
  | { isPending: false; isError: true; data: undefined; error: Error }
  | { isPending: false; isError: false; data: T; error: undefined };

const dataState = <T>(data: T | undefined, error: Error | undefined): DataState<T> => {
  if (data !== undefined) return { isPending: false, isError: false, data, error: undefined };
  if (error !== undefined) return { isPending: false, isError: true, data: undefined, error };
  return { isPending: true, isError: false, data: undefined, error: undefined };
};

/**
 * Status from the shared WebSocket, retaining the last snapshot offline.
 */
export const useStatus = (): DataState<Status> & { dataUpdatedAt: number; connected: boolean } => {
  const state = useConnection();
  return {
    ...dataState(state.snapshot?.status, state.error),
    dataUpdatedAt: state.updatedAt,
    connected: state.connected,
  };
};

/**
 * Every Worker of an App's last Commit with its config, from the same
 * snapshot as status, while it matches the Workers `app` lists. No HTTP
 * fetch occurs.
 */
export const useAppConfig = (app: AppStatus): DataState<AppWorkers | null> => {
  const state = useConnection();
  const config = state.snapshot?.configs[app.name];
  const current =
    config === null ||
    (config !== undefined &&
      config.workers.length === app.workers.length &&
      config.workers.every((worker, index) => worker.artifact === app.workers[index]?.artifact))
      ? config
      : undefined;
  return dataState(current, state.error);
};

/**
 * What to show in place of an App's config while it loads, fails, or was
 * never committed, in the caller's own words; `undefined` once there is a
 * config to draw.
 */
export const configNotice = (
  config: DataState<AppWorkers | null>,
  wording: { loading: string; failed: string; none: string },
): { text: string; failed: boolean } | undefined => {
  if (config.isPending) return { text: wording.loading, failed: false };
  if (config.isError) return { text: `${wording.failed}: ${String(config.error)}`, failed: true };
  if (config.data === null) return { text: wording.none, failed: false };
  return undefined;
};
