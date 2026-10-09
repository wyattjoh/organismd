// Shared public projections for the live Durable Object and vite fixtures.
import * as Effect from "effect/Effect";
import * as Schema from "effect/Schema";
import { AppConfig, publicConfig, type CommittedConfig } from "./config.ts";
import type { Snapshot } from "./messages.ts";
import { Status } from "./status.ts";

/**
 * A `GET /status` body as anonymous viewers may see it: decoding through
 * the public schema drops every private field.
 */
export const publicStatus = (raw: unknown) =>
  Schema.decodeUnknownEffect(Status)(raw).pipe(Effect.flatMap(Schema.encodeEffect(Status)));

/**
 * An App's committed config as anonymous viewers may see it, or `null` when
 * organismd recorded none.
 */
export const publicAppConfig = ({ app, version, artifact, config }: CommittedConfig) =>
  version === null || artifact === null || config === null
    ? Effect.succeed(null)
    : Schema.encodeEffect(AppConfig)(publicConfig(app, version, artifact, config));

/**
 * Serializes the snapshot frame viewers receive: public status and each
 * App's public config, keyed by App name.
 */
export const snapshotFrame = (status: Snapshot["status"], configs: Snapshot["configs"]): string =>
  JSON.stringify({ type: "snapshot", status, configs } satisfies Snapshot);
