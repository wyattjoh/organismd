import { useEffect, useSyncExternalStore } from "react";
import { createConnection } from "./connection.ts";
import type { AppWorkers } from "./config.ts";
import type { LogTarget } from "./feed.ts";
import type { LogLine } from "./messages.ts";
import { sameArtifacts, type AppStatus, type Status } from "./status.ts";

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
export const useAppWorkers = (app: AppStatus): DataState<AppWorkers | null> => {
  const state = useConnection();
  const workers = state.snapshot?.workers[app.name];
  const current =
    workers === null || (workers !== undefined && sameArtifacts(workers.workers, app.workers))
      ? workers
      : undefined;
  return dataState(current, state.error);
};

/**
 * What to show in place of an App's config while it loads, fails, or was
 * never committed, in the caller's own words; `undefined` once there is a
 * config to draw.
 */
export const configNotice = (
  workers: DataState<AppWorkers | null>,
  wording: { loading: string; failed: string; none: string },
): { text: string; failed: boolean } | undefined => {
  if (workers.isPending) return { text: wording.loading, failed: false };
  if (workers.isError) return { text: `${wording.failed}: ${String(workers.error)}`, failed: true };
  if (workers.data === null) return { text: wording.none, failed: false };
  return undefined;
};

/**
 * Follows `target`'s logs over the shared WebSocket while mounted, nothing
 * while it is `undefined`: the recent lines, oldest first, and the
 * position of the first, or `undefined` until the first logs frame for
 * them arrives.
 */
export const useAppLogs = (
  target: LogTarget | undefined,
): { lines: readonly LogLine[]; offset: number } | undefined => {
  const state = useConnection();
  const app = target?.app;
  const worker = target?.worker;
  useEffect(() => {
    if (app === undefined || worker === undefined) return;
    return connection.followLogs({ app, worker });
  }, [app, worker]);
  const logs = state.logs;
  const current = logs !== undefined && logs.app === app && logs.worker === worker;
  return current ? logs : undefined;
};
