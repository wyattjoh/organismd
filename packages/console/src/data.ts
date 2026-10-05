import { useQuery } from "@tanstack/react-query";
import * as Effect from "effect/Effect";
import * as Schema from "effect/Schema";
import * as FetchHttpClient from "effect/unstable/http/FetchHttpClient";
import * as HttpClient from "effect/unstable/http/HttpClient";
import { AppConfig } from "./config.ts";
import { Status } from "./status.ts";

/**
 * Fetches and decodes `/api/status` from the console's own Worker.
 */
export const fetchStatus = Effect.gen(function* () {
  const client = (yield* HttpClient.HttpClient).pipe(HttpClient.filterStatusOk);
  const response = yield* client.get("/api/status");
  return yield* Schema.decodeUnknownEffect(Status)(yield* response.json);
}).pipe(Effect.provide(FetchHttpClient.layer));

/**
 * The Organism's status, refreshed every five seconds.
 */
export const useStatus = () =>
  useQuery({
    queryKey: ["status"],
    queryFn: ({ signal }) => Effect.runPromise(fetchStatus, { signal }),
    refetchInterval: 5_000,
  });

/**
 * Fetches and decodes an App's committed config, or `null` when it has none.
 */
export const fetchAppConfig = (app: string) =>
  Effect.gen(function* () {
    const response = yield* (yield* HttpClient.HttpClient).get(
      `/api/apps/${encodeURIComponent(app)}/config`,
    );
    if (response.status === 404) return null;
    return yield* Schema.decodeUnknownEffect(AppConfig)(yield* response.json);
  }).pipe(Effect.provide(FetchHttpClient.layer));

/**
 * An App's committed config; it only changes with a new Version.
 */
export const useAppConfig = (app: string, version: string | null) =>
  useQuery({
    queryKey: ["config", app, version],
    queryFn: ({ signal }) => Effect.runPromise(fetchAppConfig(app), { signal }),
    staleTime: Infinity,
  });
