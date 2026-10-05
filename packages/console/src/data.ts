import { useQuery } from "@tanstack/react-query";
import * as Effect from "effect/Effect";
import * as Schema from "effect/Schema";
import * as FetchHttpClient from "effect/unstable/http/FetchHttpClient";
import * as HttpClient from "effect/unstable/http/HttpClient";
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
