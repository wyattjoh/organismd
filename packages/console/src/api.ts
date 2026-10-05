// PROTOTYPE: the Worker's `/api/*` bodies, shared by the Worker and `vite dev`.
import * as Effect from "effect/Effect";
import * as Schema from "effect/Schema";
import { AppConfig, publicConfig } from "./config.ts";
import { fixtureConfigs, fixtureStatus } from "./fixture.ts";
import { Status } from "./status.ts";

/**
 * The fixture as anonymous viewers may see it: decoding through the public
 * schema drops every private field.
 */
export const publicStatus = Schema.decodeUnknownEffect(Status)(fixtureStatus).pipe(
  Effect.flatMap(Schema.encodeEffect(Status)),
);

/**
 * An App's committed config as anonymous viewers may see it, or `null` when
 * the App has no Version.
 */
export const publicAppConfig = (name: string) =>
  Effect.gen(function* () {
    const app = fixtureStatus.apps.find((candidate) => candidate.name === name);
    const raw = fixtureConfigs[name];
    if (!app?.version || !raw) return null;
    const view = publicConfig(name, app.version, raw.artifact, raw.config, raw.assetFiles);
    return yield* Schema.encodeEffect(AppConfig)(view);
  });

/**
 * The `/api/apps/{name}/config` path's App name, if `pathname` is one.
 */
export const configPath = (pathname: string) =>
  /^\/api\/apps\/([^/]+)\/config$/.exec(pathname)?.[1];
