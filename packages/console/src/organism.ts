// organismd's API as the console Worker reaches it, over TCP: `ORGANISM_URL`
// is a plain var, and the bearer token `ORGANISM_API_TOKEN` a Brokered
// secret, so it never enters the Worker's Artifact.
import * as Config from "effect/Config";
import * as Effect from "effect/Effect";
import * as Schema from "effect/Schema";
import * as HttpClient from "effect/unstable/http/HttpClient";
import * as HttpClientRequest from "effect/unstable/http/HttpClientRequest";
import * as HttpClientResponse from "effect/unstable/http/HttpClientResponse";
import { CommittedConfig } from "./config.ts";

/**
 * A client for organismd's `GET /status` and `GET /apps/{name}/config`.
 */
export const Organism = Effect.gen(function* () {
  const url = yield* Config.String("ORGANISM_URL");
  const token = yield* Config.Redacted("ORGANISM_API_TOKEN");
  const client = (yield* HttpClient.HttpClient).pipe(
    HttpClient.mapRequest((request) =>
      request.pipe(HttpClientRequest.prependUrl(url), HttpClientRequest.bearerToken(token)),
    ),
  );
  return {
    /** The raw `GET /status` body. */
    status: client.get("/status").pipe(
      Effect.flatMap(HttpClientResponse.filterStatusOk),
      Effect.flatMap((response) => response.json),
    ),
    /** An App's committed config, or `undefined` when no such App exists. */
    config: (name: string) =>
      Effect.gen(function* () {
        const response = yield* client.get(`/apps/${encodeURIComponent(name)}/config`);
        if (response.status === 404) return undefined;
        const ok = yield* HttpClientResponse.filterStatusOk(response);
        return yield* Schema.decodeUnknownEffect(CommittedConfig)(yield* ok.json);
      }),
  };
});
