import { useSyncExternalStore } from "react";
import { createConnection } from "./connection.ts";
import type { AppConfig } from "./config.ts";
import type { Status } from "./status.ts";

const connection = createConnection(() => {
  const url = new URL("/api/live", window.location.href);
  url.protocol = url.protocol === "https:" ? "wss:" : "ws:";
  return new WebSocket(url);
});

const useConnection = () => useSyncExternalStore(connection.subscribe, connection.getSnapshot);

type DataState<T> =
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
 * An App's config from the same snapshot as status. No HTTP fetch occurs.
 */
export const useAppConfig = (app: string, version: string | null): DataState<AppConfig | null> => {
  const state = useConnection();
  const config = state.snapshot?.configs[app];
  const current = config === null || config?.version === version ? config : undefined;
  return dataState(current, state.error);
};
