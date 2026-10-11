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
 * Validated frames shared by production, fixtures and the browser.
 */
export const ServerMessage = Schema.Union([Snapshot, FeedError]);

/**
 * The decoded public snapshot sent over the WebSocket.
 */
export type Snapshot = typeof Snapshot.Type;

/**
 * The decoded failure frame.
 */
export type FeedError = typeof FeedError.Type;
