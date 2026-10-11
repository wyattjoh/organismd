// Shared public projections for the live Durable Object and vite fixtures.
import * as Effect from "effect/Effect";
import * as Schema from "effect/Schema";
import { AppWorkers, publicConfig, type CommittedWorkers } from "./config.ts";
import type { Snapshot } from "./messages.ts";
import { Status } from "./status.ts";

/**
 * A `GET /status` body as anonymous viewers may see it: decoding through
 * the public schema drops every private field.
 */
export const publicStatus = (raw: unknown) =>
  Schema.decodeUnknownEffect(Status)(raw).pipe(Effect.flatMap(Schema.encodeEffect(Status)));

/**
 * Every Worker of an App's last Commit as anonymous viewers may see it, or
 * `null` when organismd recorded none.
 */
export const publicAppWorkers = ({ app, version, workers }: CommittedWorkers) =>
  version === null || workers.length === 0
    ? Effect.succeed(null)
    : Schema.encodeEffect(AppWorkers)({
        app,
        version,
        workers: workers.map(({ role, script, alias, artifact, config }) => ({
          role,
          script,
          ...(alias === undefined ? {} : { alias }),
          artifact,
          config: publicConfig(app, version, artifact, config),
        })),
      });

/**
 * Serializes the snapshot frame viewers receive: public status and each
 * App's public Workers, keyed by App name.
 */
export const snapshotFrame = (status: Snapshot["status"], configs: Snapshot["configs"]): string =>
  JSON.stringify({ type: "snapshot", status, configs } satisfies Snapshot);
