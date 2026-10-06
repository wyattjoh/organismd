// organismd's API as the console Worker reaches it, over TCP: `ORGANISM_URL`
// is a plain var, and the bearer token `ORGANISM_API_TOKEN` a Brokered
// secret, so it never enters the Worker's Artifact.
import * as Config from "effect/Config";
import * as Effect from "effect/Effect";
import * as Schema from "effect/Schema";
import * as Stream from "effect/Stream";
import * as HttpClient from "effect/unstable/http/HttpClient";
import * as HttpClientRequest from "effect/unstable/http/HttpClientRequest";
import * as HttpClientResponse from "effect/unstable/http/HttpClientResponse";
import { CommittedConfig } from "./config.ts";

/**
 * A client for organismd's `GET /events` and `GET /apps/{name}/config`.
 */
export const Organism = Effect.sync(() => {
  // Resolve at request time from the Worker's explicit env bindings, not
  // from the deploy machine's environment during Alchemy's Init phase.
  const client = Effect.gen(function* () {
    const url = yield* Config.String("ORGANISM_URL");
    const token = yield* Config.Redacted("ORGANISM_API_TOKEN");
    return (yield* HttpClient.HttpClient).pipe(
      HttpClient.mapRequest((request) =>
        request.pipe(HttpClientRequest.prependUrl(url), HttpClientRequest.bearerToken(token)),
      ),
    );
  });
  return {
    /**
     * Consumes organismd's authenticated latest-value status feed. A silent
     * or broken connection fails, allowing the Durable Object to reconnect.
     */
    watch: (onStatus: (raw: unknown) => Effect.Effect<void, unknown>) =>
      Effect.gen(function* () {
        const response = yield* (yield* client)
          .get("/events")
          .pipe(Effect.flatMap(HttpClientResponse.filterStatusOk), Effect.timeout("15 seconds"));
        yield* response.stream.pipe(
          Stream.decodeText(),
          Stream.splitLines,
          Stream.timeout("15 seconds"),
          Stream.runForEach((line) =>
            Effect.try(() => JSON.parse(line) as unknown).pipe(Effect.flatMap(onStatus)),
          ),
        );
      }).pipe(Effect.scoped),
    /** An App's committed config, or `undefined` when no such App exists. */
    config: (name: string) =>
      Effect.gen(function* () {
        const response = yield* (yield* client).get(`/apps/${encodeURIComponent(name)}/config`);
        if (response.status === 404) return undefined;
        const ok = yield* HttpClientResponse.filterStatusOk(response);
        return yield* Schema.decodeUnknownEffect(CommittedConfig)(yield* ok.json);
      }).pipe(Effect.timeout("10 seconds")),
  };
});
