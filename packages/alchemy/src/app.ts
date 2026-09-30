// `Organism.App`: the organism-only settings of one App (Hosts, Nodes,
// resources, env) and the Worker it serves. Create and update apply the
// configuration, then Commit the Worker's Artifact; delete removes the App
// and its Prefix (ADR 0007).
import type * as Cloudflare from "alchemy/Cloudflare";
import { isResolved } from "alchemy/Diff";
import * as Provider from "alchemy/Provider";
import { Resource } from "alchemy/Resource";
import * as Data from "effect/Data";
import * as Effect from "effect/Effect";
import * as Client from "./client.ts";
import { defaultScriptName } from "./name.ts";

/**
 * The props of an {@link App}.
 */
export type AppProps = {
  /**
   * The App's Primary Worker.
   */
  worker: Cloudflare.Worker;
  /**
   * The hostnames Ingress routes to this App. At least one is required.
   */
  hosts: string[];
  /**
   * How many Nodes the App's Fleet runs.
   * @default 1
   */
  nodes?: number;
  /**
   * The memory limit of each Node, in MB. Unset leaves the limit to
   * organismd.
   */
  memoryMb?: number;
  /**
   * The placement weight of each Node. Unset leaves it to organismd.
   */
  placementWeight?: number;
  /**
   * Environment variables passed through to each Node's celld process.
   */
  env?: Record<string, string>;
  /**
   * Pins the App's name, which is also its Prefix. By default the name is
   * Alchemy's full physical name including the instance ID, so a Replacement
   * gets a fresh Prefix. A pinned name that a live App already has is
   * refused.
   */
  name?: string;
};

/**
 * The attributes of a deployed {@link App}.
 */
export type AppAttributes = {
  /**
   * The App's name, which is also its Prefix.
   */
  name: string;
  hosts: string[];
  nodes: number;
  memoryMb: number | undefined;
  placementWeight: number | undefined;
  env: Record<string, string>;
  /**
   * The Artifact the App last Committed.
   */
  artifact: string | undefined;
  /**
   * The Version the App serves.
   */
  version: string | undefined;
  /**
   * `urls[0]`.
   */
  url: string | undefined;
  /**
   * One URL per Host.
   */
  urls: string[];
};

/**
 * An App an Organism runs: one Fleet, one Prefix, and a set of Hosts.
 */
export type App = Resource<"Organism.App", AppProps, AppAttributes, never, Cloudflare.Providers>;

/**
 * Declares an App serving `worker` on `hosts`.
 *
 * @example
 * ```ts
 * const api = yield* Api;
 * const app = yield* Organism.App("Shop", { worker: api, hosts: ["shop.example"] });
 * ```
 */
export const App = Resource<App>("Organism.App");

/**
 * The App's configuration was refused, such as a pinned name a live App
 * already has.
 */
export class AppConflictError extends Data.TaggedError("AppConflictError")<{
  readonly message: string;
}> {}

type WorkerAttributes = Cloudflare.Worker["Attributes"];

/**
 * The resolved props: the Worker reference arrives as its attributes.
 */
type Resolved = Omit<AppProps, "worker"> & { worker: WorkerAttributes };

const urlsOf = (hosts: string[]) => hosts.map((host) => `http://${host}`);

const configOf = (props: Resolved) => ({
  hosts: props.hosts,
  nodes: props.nodes ?? 1,
  memoryMb: props.memoryMb,
  placementWeight: props.placementWeight,
  env: props.env ?? {},
});

type Config = ReturnType<typeof configOf>;

const sameConfig = (a: Config, b: Config) => JSON.stringify(a) === JSON.stringify(b);

const configOfAttributes = (attributes: AppAttributes): Config => ({
  hosts: attributes.hosts,
  nodes: attributes.nodes,
  memoryMb: attributes.memoryMb,
  placementWeight: attributes.placementWeight,
  env: attributes.env,
});

const artifactOf = (props: Resolved) => props.worker.hash?.bundle;

/**
 * The App's name: the pinned one, or the normalized physical name.
 */
const nameOf = (id: string, instanceId: string, props: { name?: string }) =>
  props.name === undefined ? defaultScriptName(id, instanceId) : Effect.succeed(props.name);

/**
 * The live App provider, backed by organismd's API.
 */
export const AppLive = () =>
  Provider.effect(
    App,
    Effect.gen(function* () {
      const client = yield* Client.fromEnv().pipe(Effect.orDie);
      return {
        stables: ["name"],
        diff: Effect.fn(function* ({ id, instanceId, olds, news, output }) {
          if (output === undefined) {
            return undefined;
          }
          // A pinned name that changes is a new App under a new Prefix.
          const pinned = (news as { name?: unknown }).name;
          if (pinned !== (olds as AppProps).name) {
            const name = isResolved(pinned)
              ? yield* nameOf(id, instanceId, { name: pinned as string | undefined })
              : undefined;
            if (name !== output.name) {
              return { action: "replace" } as const;
            }
          }
          if (!isResolved(news)) {
            return { action: "update" } as const;
          }
          const props = news as unknown as Resolved;
          return sameConfig(configOf(props), configOfAttributes(output)) &&
            artifactOf(props) === output.artifact
            ? ({ action: "noop" } as const)
            : ({ action: "update" } as const);
        }),
        reconcile: Effect.fn(function* ({ id, instanceId, news, output }) {
          const props = news as unknown as Resolved;
          const name = yield* nameOf(id, instanceId, props);
          const config = configOf(props);
          const created = output === undefined;
          if (created) {
            yield* client
              .createApp({
                name,
                hosts: config.hosts,
                nodes: config.nodes,
                // organismd refuses fields it doesn't know, so unset
                // settings are left out.
                ...(config.memoryMb === undefined ? {} : { memoryMb: config.memoryMb }),
                ...(config.placementWeight === undefined
                  ? {}
                  : { placementWeight: config.placementWeight }),
                ...(Object.keys(config.env).length === 0 ? {} : { env: config.env }),
              })
              .pipe(
                Effect.catchIf(
                  (error) => error.status === 409,
                  (error) =>
                    Effect.fail(
                      new AppConflictError({
                        message: `Organism: App ${id} can't use the name ${name}: ${error.message}. Pick another \`name\`, or leave it unset so each stage gets its own App.`,
                      }),
                    ),
                ),
              );
          } else if (!sameConfig(config, configOfAttributes(output))) {
            yield* client.updateApp(name, {
              hosts: config.hosts,
              nodes: config.nodes,
              // null clears a limit an earlier deploy set.
              memoryMb: config.memoryMb ?? null,
              placementWeight: config.placementWeight ?? null,
              env: config.env,
            });
          }

          const artifact = artifactOf(props);
          let version = output?.version;
          if (artifact !== undefined && (created || artifact !== output?.artifact)) {
            const committed = client.commit(name, artifact);
            version = yield* created
              ? // A first Commit that fails leaves no App behind, so a retry
                // can create it again under the same name.
                committed.pipe(Effect.tapError(() => client.deleteApp(name).pipe(Effect.ignore)))
              : committed;
          }

          const urls = urlsOf(config.hosts);
          const attributes: AppAttributes = {
            name,
            ...config,
            artifact,
            version,
            url: urls[0],
            urls,
          };
          return attributes;
        }),
        delete: Effect.fn(function* ({ output }) {
          yield* client.deleteApp(output.name);
        }),
      };
    }),
  );

/**
 * The App under `alchemy dev`: there is no organismd, so the App only
 * reports the local Worker's URLs.
 */
export const AppLocal = () =>
  Provider.succeed(App, {
    reconcile: Effect.fn(function* ({ id, instanceId, news }) {
      const props = news as unknown as Resolved;
      const config = configOf(props);
      const attributes: AppAttributes = {
        name: yield* nameOf(id, instanceId, props),
        ...config,
        artifact: undefined,
        version: undefined,
        url: props.worker.url,
        urls: props.worker.urls,
      };
      return attributes;
    }),
    delete: () => Effect.void,
  });
