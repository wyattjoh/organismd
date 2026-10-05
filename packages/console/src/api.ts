// The Worker's `/api/*` bodies, shared by the Worker and `vite dev`: organismd's
// own responses, cut down to what anonymous viewers may see.
import * as Effect from "effect/Effect";
import * as Schema from "effect/Schema";
import { AppConfig, publicConfig, type CommittedConfig } from "./config.ts";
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
 * The `/api/apps/{name}/config` path's App name, if `pathname` is one.
 */
export const configPath = (pathname: string) =>
  /^\/api\/apps\/([^/]+)\/config$/.exec(pathname)?.[1];
