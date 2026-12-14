import * as Schema from "effect/Schema";
import { AppWorkers } from "./config.ts";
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
export const ServerMessage = Schema.Union([Snapshot, FeedError, Logs]);

/**
 * The one frame a viewer sends: follow `app`'s logs in place of any App
 * before, or none with `null`. With a `worker`, only that Worker's lines
 * and the Node's, which no Worker printed; with `null`, every line.
 */
export const Subscribe = Schema.Struct({
  type: Schema.Literal("subscribe"),
  app: Schema.NullOr(Schema.String),
  worker: Schema.NullOr(Schema.String),
});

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
  let frame: Subscribe;
  try {
    frame = Schema.decodeUnknownSync(Subscribe)(typeof raw === "string" ? JSON.parse(raw) : raw);
  } catch {
    return undefined;
  }
  const { app, worker } = frame;
  if (app === null) return worker === null ? frame : undefined;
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
