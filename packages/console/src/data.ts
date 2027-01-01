import * as Context from "effect/Context";
import * as Effect from "effect/Effect";
import * as Layer from "effect/Layer";
import * as Queue from "effect/Queue";
import * as Schema from "effect/Schema";
import * as Stream from "effect/Stream";
import { UiSchema } from "effect/ui";
import { AppWorkers } from "./config.ts";
import { createConnection, type ConnectionState } from "./connection.ts";
import { Deploy, DeploysStatus } from "./deploys.ts";
import type { LogTarget } from "./feed.ts";
import { LogLine, Snapshot } from "./messages.ts";
import { MetricsFigures, MetricsStatus, type MetricsTarget } from "./metrics.ts";
import { sameArtifacts, type AppStatus } from "./status.ts";

/**
 * What the shared WebSocket has shown so far: the last snapshot, kept while
 * offline, and why there is none or why it is stale.
 */
export const Feed = Schema.Struct({
  snapshot: Schema.NullOr(Snapshot),
  error: Schema.NullOr(Schema.String),
  connected: Schema.Boolean,
  updatedAt: Schema.Number,
});

/**
 * Decoded type of {@link Feed}.
 */
export type Feed = typeof Feed.Type;

/**
 * The lines kept of a followed App or Worker, oldest first, and the position
 * of the first since the view started over.
 */
export const LogWindow = Schema.Struct({
  lines: Schema.Array(LogLine),
  offset: Schema.Number,
});

/**
 * Decoded type of {@link LogWindow}.
 */
export type LogWindow = typeof LogWindow.Type;

/**
 * A followed App's deploy history.
 */
export const DeploysState = Schema.Struct({
  state: DeploysStatus,
  deploys: Schema.Array(Deploy),
});

/**
 * Decoded type of {@link DeploysState}.
 */
export type DeploysState = typeof DeploysState.Type;

/**
 * The followed figures; `metrics` is `null` unless `state` is `ready`.
 */
export const MetricsState = Schema.Struct({
  state: MetricsStatus,
  metrics: Schema.NullOr(MetricsFigures),
  readAt: Schema.NullOr(Schema.Number),
  stale: Schema.Boolean,
});

/**
 * Decoded type of {@link MetricsState}.
 */
export type MetricsState = typeof MetricsState.Type;

/**
 * An App's committed Workers from the live snapshot: pending until one
 * matches the App's status, failed while there is none and the connection
 * failed, else the Workers, or `null` when none were committed.
 */
export const ConfigState = UiSchema.TaggedEnum({
  Pending: {},
  Failed: { error: Schema.String },
  Ready: { data: Schema.NullOr(AppWorkers) },
});

/**
 * Decoded type of {@link ConfigState}.
 */
export type ConfigState = typeof ConfigState.Type;

const feedOf = (state: ConnectionState): Feed => ({
  snapshot: state.snapshot ?? null,
  error: state.error === undefined ? null : String(state.error),
  connected: state.connected,
  updatedAt: state.updatedAt,
});

/**
 * The browser's one connection to `/api/live`, open while either stream
 * runs. No HTTP fetch occurs.
 */
export class Live extends Context.Service<
  Live,
  {
    /** The feed now, then each change of it. */
    readonly feed: Stream.Stream<Feed>;
    /**
     * Follows `target`'s logs for as long as the stream runs, starting with
     * the first logs frame for them.
     */
    readonly logs: (target: LogTarget) => Stream.Stream<LogWindow>;
    /** Follows an App's deploy history for as long as the stream runs. */
    readonly deploys: (app: string) => Stream.Stream<DeploysState>;
    /**
     * Follows the figures of `target` for as long as the stream runs, starting
     * with the first frame for them.
     */
    readonly metrics: (target: MetricsTarget) => Stream.Stream<MetricsState>;
  }
>()("@wyattjoh/organism-console/data/Live") {
  /**
   * Serves a connection's state as streams.
   *
   * @param connection - The reconnecting WebSocket to share.
   * @returns The Layer providing it.
   */
  static readonly layerConnection = (connection: ReturnType<typeof createConnection>) => {
    // Only the latest state matters, so a slow reader skips the ones between.
    const states = Stream.callback<ConnectionState>(
      (queue) =>
        Effect.acquireRelease(
          Effect.sync(() => {
            const offer = () => Queue.offerUnsafe(queue, connection.getSnapshot());
            const unsubscribe = connection.subscribe(offer);
            offer();
            return unsubscribe;
          }),
          (unsubscribe) => Effect.sync(unsubscribe),
        ),
      { bufferSize: 1, strategy: "sliding" },
    );
    const follow = (target: LogTarget) =>
      Effect.acquireRelease(
        Effect.sync(() => connection.followLogs(target)),
        (unfollow) => Effect.sync(unfollow),
      );
    const followDeploys = (app: string) =>
      Effect.acquireRelease(
        Effect.sync(() => connection.followDeploys(app)),
        (unfollow) => Effect.sync(unfollow),
      );
    const followMetrics = (target: MetricsTarget) =>
      Effect.acquireRelease(
        Effect.sync(() => connection.followMetrics(target)),
        (unfollow) => Effect.sync(unfollow),
      );
    return Layer.succeed(
      Live,
      Live.of({
        feed: states.pipe(
          Stream.map(feedOf),
          Stream.changesWith(
            (a, b) =>
              a.snapshot === b.snapshot &&
              a.error === b.error &&
              a.connected === b.connected &&
              a.updatedAt === b.updatedAt,
          ),
        ),
        logs: (target) =>
          Stream.unwrap(Effect.as(follow(target), states)).pipe(
            Stream.map(({ logs }) => logs),
            Stream.filter(
              (logs) =>
                logs !== undefined && logs.app === target.app && logs.worker === target.worker,
            ),
            Stream.changesWith((a, b) => a === b),
            Stream.map((logs) => ({ lines: logs?.lines ?? [], offset: logs?.offset ?? 0 })),
          ),
        deploys: (app) =>
          Stream.unwrap(Effect.as(followDeploys(app), states)).pipe(
            Stream.map(({ deploys }) => deploys),
            Stream.changesWith((a, b) => a === b),
            Stream.filter(
              (history): history is NonNullable<typeof history> => history?.app === app,
            ),
            Stream.map(({ state, deploys }) => ({ state, deploys })),
          ),
        metrics: (target) =>
          Stream.unwrap(Effect.as(followMetrics(target), states)).pipe(
            Stream.map(({ metrics }) => metrics),
            Stream.changesWith((a, b) => a === b),
            Stream.filter(
              (read): read is NonNullable<typeof read> =>
                read?.app === target.app &&
                read.worker === target.worker &&
                read.range === target.range,
            ),
            Stream.map(({ state, metrics, readAt, stale }) => ({ state, metrics, readAt, stale })),
          ),
      }),
    );
  };

  /**
   * Connects to the `/api/live` of the page's own origin.
   */
  static readonly layer = Layer.suspend(() =>
    Live.layerConnection(
      createConnection(() => {
        const url = new URL("/api/live", window.location.href);
        url.protocol = url.protocol === "https:" ? "wss:" : "ws:";
        return new WebSocket(url);
      }),
    ),
  );
}

/**
 * Every Worker of an App's last Commit with its config, from the same
 * snapshot as status, while it matches the Workers `app` lists.
 */
export const configState = (feed: Feed, app: AppStatus): ConfigState => {
  const workers = feed.snapshot?.workers[app.name];
  if (workers === null || (workers !== undefined && sameArtifacts(workers.workers, app.workers))) {
    return ConfigState.Ready({ data: workers });
  }
  return feed.error === null ? ConfigState.Pending() : ConfigState.Failed({ error: feed.error });
};

/**
 * The Workers a {@link ConfigState} holds, if any.
 */
export const workersIn = (config: ConfigState): AppWorkers["workers"] =>
  config._tag === "Ready" ? (config.data?.workers ?? []) : [];

/**
 * What to show in place of an App's config while it loads, fails, or was
 * never committed, in the caller's own words; `undefined` once there is a
 * config to draw.
 */
export const configNotice = (
  config: ConfigState,
  wording: { loading: string; failed: string; none: string },
): { text: string; failed: boolean } | undefined => {
  if (config._tag === "Pending") return { text: wording.loading, failed: false };
  if (config._tag === "Failed") {
    return { text: `${wording.failed}: ${config.error}`, failed: true };
  }
  return config.data === null ? { text: wording.none, failed: false } : undefined;
};
