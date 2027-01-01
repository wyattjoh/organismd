// organismd's authenticated TCP API. The bearer token is the Worker's
// `ORGANISM_API_TOKEN` binding, which the deploy fills with the stack's observer
// token: a native secret binding, never in the Artifact.
import * as Cloudflare from "@alchemy.run/cloudflare";
import * as Config from "effect/Config";
import * as Effect from "effect/Effect";
import * as Option from "effect/Option";
import * as Schema from "effect/Schema";
import * as Stream from "effect/Stream";
import * as FetchHttpClient from "effect/http/FetchHttpClient";
import * as HttpClient from "effect/http/HttpClient";
import * as HttpClientRequest from "effect/http/HttpClientRequest";
import * as HttpClientResponse from "effect/http/HttpClientResponse";
import { CommittedWorkers } from "./config.ts";
import type { LogTarget } from "./feed.ts";
import { NO_RANGE, OVERSIZED, type MetricsRange } from "./metrics.ts";

/**
 * The most of a metrics answer that is read. Decoding takes many times an
 * answer's size, and the Durable Object's memory is small.
 */
export const MAX_METRICS_BYTES = 8 * 1024 * 1024;

/**
 * A client for organismd's `GET /events`, and `GET /apps/{name}/workers`,
 * `/logs`, `/deploys` and `/metrics`.
 */
export const Organism = Effect.gen(function* () {
  const env = Option.getOrUndefined(
    yield* Effect.serviceOption(Cloudflare.Workers.WorkerEnvironment),
  );
  const api = env?.__ORGANISM_CONSOLE_API as
    | { fetch: (...args: Parameters<typeof globalThis.fetch>) => Promise<Response> }
    | undefined;
  // Resolve at request time from the Worker's explicit env bindings, not
  // from the deploy machine's environment during Alchemy's Init phase.
  const client = Effect.gen(function* () {
    const override = yield* Config.option(Config.String("ORGANISM_RUNTIME_URL"));
    const useBinding = api !== undefined && Option.isNone(override);
    // The URL supplies only the HTTP path on the private transport. workerd
    // connects to the daemon-owned address encoded in the service binding.
    const url = useBinding
      ? "http://organism-api.invalid"
      : Option.isSome(override)
        ? override.value
        : yield* Config.String("ORGANISM_URL");
    const token = yield* Config.Redacted("ORGANISM_API_TOKEN");
    return (yield* HttpClient.HttpClient).pipe(
      HttpClient.mapRequest((request) =>
        request.pipe(HttpClientRequest.prependUrl(url), HttpClientRequest.bearerToken(token)),
      ),
      HttpClient.transformResponse((effect) => {
        if (!useBinding) return effect;
        const fetch = (...args: Parameters<typeof globalThis.fetch>) => api.fetch(...args);
        // FetchHttpClient calls the Web function, not Bun's extra preconnect property.
        return effect.pipe(
          Effect.provideService(FetchHttpClient.Fetch, fetch as typeof globalThis.fetch),
          Effect.provideService(FetchHttpClient.RequestInit, { redirect: "manual" }),
        );
      }),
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
    /**
     * Follows `target`'s log stream, its backlog then live lines (with a
     * `worker`, only its lines and the Node's): `onOpen` once organismd
     * answers, then `onLines` with each chunk's parsed lines. Succeeds with
     * `ended` when the stream ends, as it does when the App goes, and with
     * `gone` for a 404, an App or Worker organismd doesn't have. The stream
     * may stay quiet for long, so only connecting has a timeout.
     */
    logs: (
      { app, worker }: LogTarget,
      onOpen: Effect.Effect<void>,
      onLines: (raw: readonly unknown[]) => Effect.Effect<void, unknown>,
    ) =>
      Effect.gen(function* () {
        const query = worker === null ? "" : `?worker=${encodeURIComponent(worker)}`;
        const response = yield* (yield* client)
          .get(`/apps/${encodeURIComponent(app)}/logs${query}`)
          .pipe(Effect.timeout("15 seconds"));
        if (response.status === 404) return "gone" as const;
        const ok = yield* HttpClientResponse.filterStatusOk(response);
        yield* onOpen;
        yield* ok.stream.pipe(
          Stream.decodeText(),
          Stream.splitLines,
          Stream.runForEachArray((lines) =>
            Effect.try(() => lines.map((line) => JSON.parse(line) as unknown)).pipe(
              Effect.flatMap(onLines),
            ),
          ),
        );
        return "ended" as const;
      }).pipe(Effect.scoped),
    /**
     * An App's deploy history as organismd sends it, or `undefined` for a
     * 404, as an organismd from before the route answers.
     */
    deploys: (name: string) =>
      Effect.gen(function* () {
        const response = yield* (yield* client).get(`/apps/${encodeURIComponent(name)}/deploys`);
        if (response.status === 404) return undefined;
        const ok = yield* HttpClientResponse.filterStatusOk(response);
        return yield* ok.json;
      }).pipe(Effect.timeout("10 seconds")),
    /**
     * An App's metrics over `range` as organismd sends them, or `undefined`
     * for a 404, as an organismd from before the route answers, and
     * {@link NO_RANGE} for one from before `range`, which answers 400. An answer over
     * {@link MAX_METRICS_BYTES} is dropped as soon as it is, giving
     * {@link OVERSIZED}.
     */
    metrics: (name: string, range: MetricsRange) =>
      Effect.gen(function* () {
        const response = yield* (yield* client).get(
          `/apps/${encodeURIComponent(name)}/metrics?range=${range}`,
        );
        if (response.status === 404) return undefined;
        if (response.status === 400 && range !== "24h") return NO_RANGE;
        const ok = yield* HttpClientResponse.filterStatusOk(response);
        const chunks: Uint8Array[] = [];
        let size = 0;
        yield* ok.stream.pipe(
          Stream.runForEach((chunk) => {
            size += chunk.byteLength;
            if (size > MAX_METRICS_BYTES) return Effect.fail(OVERSIZED);
            chunks.push(chunk);
            return Effect.void;
          }),
        );
        const body = new Uint8Array(size);
        let offset = 0;
        for (const chunk of chunks) {
          body.set(chunk, offset);
          offset += chunk.byteLength;
        }
        return yield* Effect.try(() => JSON.parse(new TextDecoder().decode(body)) as unknown);
      }).pipe(
        Effect.catchIf(
          (error) => error === OVERSIZED,
          () => Effect.succeed(OVERSIZED),
        ),
        Effect.scoped,
        // From when the request is sent, the feed's own queue not counted.
        // organismd may hold it 10 s for a place and read its bucket 20 s.
        Effect.timeout("35 seconds"),
      ),
    /**
     * Every Worker of an App's last Commit with its config, or `undefined`
     * when no such App exists.
     */
    workers: (name: string) =>
      Effect.gen(function* () {
        const response = yield* (yield* client).get(`/apps/${encodeURIComponent(name)}/workers`);
        if (response.status === 404) return undefined;
        const ok = yield* HttpClientResponse.filterStatusOk(response);
        return yield* Schema.decodeUnknownEffect(CommittedWorkers)(yield* ok.json);
      }).pipe(Effect.timeout("10 seconds")),
  };
});
