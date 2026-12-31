import * as Schema from "effect/Schema";
import { AppWorkers } from "./config.ts";
import { Deploys } from "./deploys.ts";
import { Metrics, MetricsRange } from "./metrics.ts";
import { Status } from "./status.ts";

/**
 * A complete public snapshot, replacing all previous status and Workers:
 * `workers` holds each App's public Workers by App name, or `null` when it
 * has none committed.
 */
export const Snapshot = Schema.Struct({
  type: Schema.Literal("snapshot"),
  status: Status,
  workers: Schema.Record(Schema.String, Schema.NullOr(AppWorkers)),
});

/**
 * The server's only failure frame; upstream details never reach viewers.
 */
export const FeedError = Schema.Struct({
  type: Schema.Literal("error"),
  message: Schema.Literal("Couldn't reach Organism"),
});

/**
 * One line of an App's Node output, as organismd's `GET /apps/{name}/logs`
 * streams it: when organismd read it (Unix milliseconds), the Node, its
 * output, the level recovered from organismd's text, the Worker that printed it
 * (`null` for a line no Worker claims) and the message.
 */
export const LogLine = Schema.Struct({
  ts: Schema.Number,
  node: Schema.String,
  stream: Schema.Literals(["stdout", "stderr"]),
  level: Schema.Literals(["debug", "info", "log", "warn", "error"]),
  worker: Schema.NullOr(Schema.String),
  message: Schema.String,
});

/**
 * Whether the view of `worker` shows `line`, as organismd's `?worker=`
 * decides: every line without a Worker, all of them, else that Worker's
 * and the Node's.
 */
export const shownFor = (line: LogLine, worker: string | null) =>
  worker === null || line.worker === null || line.worker === worker;

/**
 * The most lines the Durable Object keeps per followed App or Worker, and
 * the browser for the one it follows: organismd's own cap.
 */
export const LOG_LINES_KEPT = 2_000;

/**
 * The most message text, in UTF-16 code units, kept beside
 * {@link LOG_LINES_KEPT}: organismd's 1 MiB.
 */
export const LOG_BYTES_KEPT = 1024 * 1024;

/**
 * `before` then `added`, dropping the oldest lines past
 * {@link LOG_LINES_KEPT} or {@link LOG_BYTES_KEPT}.
 */
export const keepRecent = (before: readonly LogLine[], added: readonly LogLine[]): LogLine[] => {
  const lines = [...before, ...added].slice(-LOG_LINES_KEPT);
  let bytes = 0;
  let start = lines.length;
  while (start > 0 && bytes + lines[start - 1]!.message.length <= LOG_BYTES_KEPT) {
    start--;
    bytes += lines[start]!.message.length;
  }
  return lines.slice(start);
};

/**
 * Lines of the App, and Worker, a viewer subscribed to: `replace` starts its view over
 * with `lines` (on subscribing and after the upstream reconnects), otherwise
 * `lines` follow the ones before.
 */
export const Logs = Schema.Struct({
  type: Schema.Literal("logs"),
  app: Schema.String,
  worker: Schema.NullOr(Schema.String),
  replace: Schema.Boolean,
  lines: Schema.Array(LogLine),
});

/**
 * Validated frames shared by production, fixtures and the browser.
 */
export const ServerMessage = Schema.Union([Snapshot, FeedError, Logs, Deploys, Metrics]);

/**
 * A frame a viewer sends: follow `app`'s logs in place of any App
 * before, or none with `null`. With a `worker`, only that Worker's lines
 * and the Node's, which no Worker printed; with `null`, every line.
 */
export const Subscribe = Schema.Struct({
  type: Schema.Literal("subscribe"),
  app: Schema.NullOr(Schema.String),
  worker: Schema.NullOr(Schema.String),
});

/**
 * The other frame a viewer sends: the App whose deploy history it wants, in
 * place of any App before, or none with `null`.
 */
export const WatchDeploys = Schema.Struct({
  type: Schema.Literal("deploys"),
  app: Schema.NullOr(Schema.String),
});

/**
 * The frame a viewer sends for figures: the App, the range and, with a
 * `worker`, the one Worker whose figures it wants, in place of any before, or
 * none with a `null` `app`.
 */
export const WatchMetrics = Schema.Struct({
  type: Schema.Literal("metrics"),
  app: Schema.NullOr(Schema.String),
  worker: Schema.NullOr(Schema.String),
  range: MetricsRange,
});

// As sent: a frame that stops needs only its `app`.
const StopMetrics = Schema.Struct({
  type: Schema.Literal("metrics"),
  app: Schema.Null,
  worker: Schema.optionalKey(Schema.Null),
  range: Schema.optionalKey(MetricsRange),
});

/**
 * The longest frame a viewer may send, well past two names of 63 characters.
 */
export const MAX_CLIENT_FRAME = 1024;

// A viewer's frame as `schema` reads it, or `undefined`.
const decodeFrame = <A>(schema: Schema.Codec<A>, raw: unknown): A | undefined => {
  try {
    if (typeof raw !== "string") return Schema.decodeUnknownSync(schema)(raw);
    if (raw.length > MAX_CLIENT_FRAME) return undefined;
    return Schema.decodeUnknownSync(schema)(JSON.parse(raw));
  } catch {
    return undefined;
  }
};

// An App or script name as organismd's `app::validate_name` allows it:
// 1 to 63 lowercase letters, digits or dashes, starting and ending with a
// letter or digit.
const NAME = /^[a-z0-9](?:[a-z0-9-]{0,61}[a-z0-9])?$/;

/**
 * Decodes a viewer's frame, or `undefined` for anything but a valid
 * {@link Subscribe}: its `app` and `worker` must be valid names, so nothing a
 * viewer sends can reach organismd's request as a path or query, and a
 * `worker` needs an `app`.
 */
export const decodeSubscribe = (raw: unknown): Subscribe | undefined => {
  const frame = decodeFrame(Subscribe, raw);
  if (frame === undefined) return undefined;
  const { app, worker } = frame;
  if (app === null) return worker === null ? frame : undefined;
  return NAME.test(app) && (worker === null || NAME.test(worker)) ? frame : undefined;
};

/**
 * Decodes a viewer's {@link WatchDeploys} frame, or `undefined` for anything
 * else, its `app` a valid name, as {@link decodeSubscribe} holds its own.
 */
export const decodeWatchDeploys = (raw: unknown): WatchDeploys | undefined => {
  const frame = decodeFrame(WatchDeploys, raw);
  if (frame === undefined) return undefined;
  return frame.app === null || NAME.test(frame.app) ? frame : undefined;
};

/**
 * Decodes a viewer's {@link WatchMetrics} frame, or `undefined` for anything
 * else, its names held to what {@link decodeSubscribe} takes. A frame that
 * stops comes back whole.
 */
export const decodeWatchMetrics = (raw: unknown): WatchMetrics | undefined => {
  if (decodeFrame(StopMetrics, raw) !== undefined) {
    return { type: "metrics", app: null, worker: null, range: "24h" };
  }
  const frame = decodeFrame(WatchMetrics, raw);
  if (frame === undefined || frame.app === null) return undefined;
  const { app, worker } = frame;
  return NAME.test(app) && (worker === null || NAME.test(worker)) ? frame : undefined;
};

/**
 * The decoded public snapshot sent over the WebSocket.
 */
export type Snapshot = typeof Snapshot.Type;

/**
 * The decoded failure frame.
 */
export type FeedError = typeof FeedError.Type;

/**
 * The decoded log line.
 */
export type LogLine = typeof LogLine.Type;

/**
 * The decoded logs frame.
 */
export type Logs = typeof Logs.Type;

/**
 * The decoded subscribe frame.
 */
export type Subscribe = typeof Subscribe.Type;

/**
 * The decoded frame naming the App whose deploys a viewer wants.
 */
export type WatchDeploys = typeof WatchDeploys.Type;

/**
 * The decoded frame naming the figures a viewer wants.
 */
export type WatchMetrics = typeof WatchMetrics.Type;
