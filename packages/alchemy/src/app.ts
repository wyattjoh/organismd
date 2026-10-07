// `Organism.App`: the organism-only settings of one App (Hosts, Nodes,
// resources, env) and the Worker it serves. Create and update apply the
// configuration, then Commit the Worker's Artifact; delete removes the App
// and its Prefix (ADR 0007).
import type * as Cloudflare from "alchemy/Cloudflare";
import { isResolved } from "alchemy/Diff";
import * as Provider from "alchemy/Provider";
import { Resource } from "alchemy/Resource";
import { Stack } from "alchemy/Stack";
import * as Data from "effect/Data";
import * as Effect from "effect/Effect";
import * as Redacted from "effect/Redacted";
import { refuseUnsupported } from "./checks.ts";
import * as Client from "./client.ts";
import { commitWorker } from "./commit.ts";
import { secretsDigest } from "./env.ts";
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
   * The hostnames Ingress routes to this App. At least one is required on an
   * Organism without Tailscale; with it, the App's service name always
   * routes to the App, so `hosts` may be omitted.
   */
  hosts?: string[];
  /**
   * The memory limit of the App's Node, in MB. Unset leaves the limit to
   * organismd.
   */
  memoryMb?: number;
  /**
   * The placement weight of the App's Node. Unset leaves it to organismd.
   */
  placementWeight?: number;
  /**
   * Environment variables passed through to the Node's celld process.
   */
  env?: Record<string, string>;
  /**
   * The App's Tailscale Service, on an Organism with Tailscale enabled.
   * Setting it on an Organism without Tailscale is refused.
   */
  tailscale?: {
    /**
     * The tags the App's service carries, each `tag:name`, in place of the
     * daemon's default `serviceTags`. Each must be owned by the node's tag in
     * the tailnet policy, with approval and grant rules of its own.
     */
    tags?: string[];
  };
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
  memoryMb: number | undefined;
  placementWeight: number | undefined;
  env: Record<string, string>;
  /**
   * The tags the App's service carries in place of the daemon's default, if
   * the App sets any.
   */
  tailscaleTags: string[] | undefined;
  /**
   * The Artifact the App last Committed.
   */
  artifact: string | undefined;
  /**
   * The Version the App serves.
   */
  version: string | undefined;
  /**
   * A digest of the Brokered secrets last stored with organismd, if any.
   */
  secrets: string | undefined;
  /**
   * Whether revoking superseded App tokens failed; the next deploy retries
   * it.
   */
  revokePending: boolean;
  /**
   * The App's Tailscale Service as organismd last reported it, on an
   * Organism with Tailscale.
   */
  tailscale: AppService | undefined;
  /**
   * The public port of the App's Node on loopback, for an external ingress
   * to follow; a Roll moves it.
   */
  port: number | undefined;
  /**
   * The service's `https://` URL on an Organism with Tailscale, else
   * `http://127.0.0.1:<port>`.
   */
  url: string | undefined;
  /**
   * The service's URL, if any, then one URL per Host.
   */
  urls: string[];
};

/**
 * An App's Tailscale Service, as organismd reports it.
 */
export type AppService = {
  /**
   * `svc:<app name>`.
   */
  service: string;
  /**
   * `https://<app name>.<tailnet>.ts.net`, once organismd knows the
   * tailnet's MagicDNS suffix.
   */
  url: string | undefined;
  /**
   * `defining`, `awaitingApproval`, `serving`, `conflict` or `error`.
   */
  state: string;
  /**
   * Why the service is in conflict or failed, when it is.
   */
  error: string | undefined;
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

type WorkerAttributes = Cloudflare.Worker["Attributes"] & {
  secrets?: unknown;
};

/**
 * The resolved props: the Worker reference arrives as its attributes.
 */
type Resolved = Omit<AppProps, "worker"> & { worker: WorkerAttributes };

/**
 * The App's service from organismd's view of it, or `undefined` on an
 * Organism without Tailscale.
 */
export const serviceOf = (view: Client.AppView | undefined): AppService | undefined => {
  const tailscale = view?.tailscale;
  if (tailscale?.service === undefined || tailscale.state === undefined) {
    return undefined;
  }
  return {
    service: tailscale.service,
    url: tailscale.url ?? undefined,
    state: tailscale.state,
    error: tailscale.error ?? undefined,
  };
};

/**
 * The App's URL: its service's on an Organism with Tailscale, else its
 * Node's public port on loopback, which an external ingress fronts.
 */
export const urlOf = (service: AppService | undefined, port: number | undefined) => {
  if (service !== undefined) {
    return service.url;
  }
  return port === undefined ? undefined : `http://127.0.0.1:${port}`;
};

/**
 * The App's URLs: its service's first, when it has one, then each Host's.
 */
export const urlsOf = (hosts: string[], service: AppService | undefined) => [
  ...(service?.url === undefined ? [] : [service.url]),
  ...hosts.map((host) => `http://${host}`),
];

/**
 * Why a deploy should mention the App's service, or `undefined` while it
 * serves or is still being defined.
 */
export const serviceNotice = (id: string, service: AppService | undefined) => {
  if (service === undefined) {
    return undefined;
  }
  const why = service.error === undefined ? "" : `: ${service.error}`;
  switch (service.state) {
    case "awaitingApproval":
      return `Organism: App ${id}'s Tailscale Service ${service.service} is awaitingApproval; the App is deployed, but the tailnet hasn't approved this node to host the service. Check the policy's \`autoApprovers.services\` for its tags, or approve it in the admin console`;
    case "conflict":
      return `Organism: App ${id}'s Tailscale Service ${service.service} is in conflict${why}; the App is deployed, but organismd leaves a service it doesn't own alone. Delete that service or pin another \`name\``;
    case "error":
      return `Organism: App ${id}'s Tailscale Service ${service.service} is in error${why}; the App is deployed, and organismd keeps retrying the service`;
    default:
      return undefined;
  }
};

/**
 * How long a deploy waits for organismd to settle the App's service: to know
 * its URL and see it defined and approved.
 */
const SERVICE_SETTLE_MS = 30_000;
const SERVICE_POLL_MS = 500;
/**
 * States a deploy waits out, since a tailnet with an approval rule usually
 * approves a new service within seconds.
 */
const UNSETTLED = new Set(["defining", "awaitingApproval"]);

const configOf = (props: Resolved) => ({
  hosts: props.hosts ?? [],
  memoryMb: props.memoryMb,
  placementWeight: props.placementWeight,
  env: props.env ?? {},
  tailscaleTags: props.tailscale?.tags,
});

type Config = ReturnType<typeof configOf>;

const sameConfig = (a: Config, b: Config) => JSON.stringify(a) === JSON.stringify(b);

const configOfAttributes = (attributes: AppAttributes): Config => ({
  hosts: attributes.hosts,
  memoryMb: attributes.memoryMb,
  placementWeight: attributes.placementWeight,
  env: attributes.env,
  tailscaleTags: attributes.tailscaleTags,
});

const artifactOf = (props: Resolved) => props.worker.hash?.bundle;

/**
 * The Worker's Brokered secrets (ADR 0005), which its provider hands over as
 * a `Redacted` attribute.
 */
const secretsOf = (props: Resolved): Record<string, string> => {
  const secrets = props.worker.secrets;
  if (Redacted.isRedacted(secrets)) {
    return Redacted.value(secrets) as Record<string, string>;
  }
  return {};
};

/**
 * The name of a new App: the pinned one, or the normalized physical name.
 * An existing App keeps the name it was created with (`output.name`), so a
 * logical-ID rename through `renamedFrom` never moves its Prefix.
 */
const nameOf = (id: string, instanceId: string, props: { name?: string | undefined }) =>
  props.name === undefined ? defaultScriptName(id, instanceId) : Effect.succeed(props.name);

/**
 * The tag an App records as its owner: this Alchemy resource instance. A
 * create whose response was lost finds its App again by it.
 */
const ownerOf = Effect.fn(function* (fqn: string, instanceId: string) {
  const stack = yield* Stack;
  return `alchemy:${stack.name}/${stack.stage}/${fqn}/${instanceId}`;
});

/**
 * The configuration organismd reports for an App. Settings it doesn't report
 * read as unset.
 */
const configOfView = (view: Client.AppView): Config => ({
  hosts: view.hosts,
  memoryMb: view.memoryMb ?? undefined,
  placementWeight: view.placementWeight ?? undefined,
  env: view.env ?? {},
  tailscaleTags: view.tailscale?.tags,
});

/**
 * Attributes for an App found on organismd rather than created by this run.
 * The Artifact is unknown, so the next reconcile Commits again.
 */
const attributesOfView = (view: Client.AppView): AppAttributes => {
  const config = configOfView(view);
  const tailscale = serviceOf(view);
  return {
    name: view.name,
    ...config,
    tailscale,
    artifact: undefined,
    version: view.version ?? undefined,
    // Unknown too, so the next reconcile stores the secrets again.
    secrets: undefined,
    revokePending: false,
    port: view.port,
    url: urlOf(tailscale, view.port),
    urls: urlsOf(config.hosts, tailscale),
  };
};

/**
 * The live App provider, backed by organismd's API.
 */
export const AppLive = () =>
  Provider.effect(
    App,
    Effect.gen(function* () {
      const client = yield* Client.fromEnv().pipe(Effect.orDie);

      /**
       * The App named `name` if this resource instance created it.
       */
      const owned = Effect.fn(function* (name: string, fqn: string, instanceId: string) {
        const view = yield* client.getApp(name);
        const owner = yield* ownerOf(fqn, instanceId);
        return view?.owner === owner ? view : undefined;
      });

      /**
       * The App's service once organismd knows its URL and it is neither
       * `defining` nor `awaitingApproval`, or as it stands after
       * {@link SERVICE_SETTLE_MS}, with its Node's port as of then. A
       * service that never serves doesn't fail the deploy.
       */
      const settledService = Effect.fn(function* (name: string) {
        let view = yield* client.getApp(name);
        let service = serviceOf(view);
        for (
          let waited = 0;
          service !== undefined &&
          (service.url === undefined || UNSETTLED.has(service.state)) &&
          waited < SERVICE_SETTLE_MS;
          waited += SERVICE_POLL_MS
        ) {
          yield* Effect.sleep(SERVICE_POLL_MS);
          view = yield* client.getApp(name);
          service = serviceOf(view);
        }
        return { service, port: view?.port };
      });

      return {
        stables: ["name"],
        // Recovers a create that was interrupted after organismd made the
        // App, for a retried deploy and for a destroy alike. Only an App this
        // resource instance owns is reported; any other App under the name
        // reads as absent, so a create still refuses it and a destroy never
        // deletes it.
        read: Effect.fn(function* ({ id, fqn, instanceId, olds, output }) {
          if ((yield* Stack).resources[fqn] !== undefined) {
            yield* refuseUnsupported(client);
          }
          const props = olds as { name?: unknown };
          if (output === undefined && props.name !== undefined && typeof props.name !== "string") {
            return undefined;
          }
          const name =
            output?.name ??
            (yield* nameOf(id, instanceId, { name: props.name as string | undefined }));
          const view = yield* owned(name, fqn, instanceId);
          return view === undefined ? undefined : attributesOfView(view);
        }),
        diff: ({ olds, news, output }) =>
          Effect.sync(() => {
            if (output === undefined) {
              return undefined;
            }
            // Pinning a different name is a new App under a new Prefix.
            // Unpinning keeps the App it already has.
            const pinned = (news as { name?: unknown }).name;
            if (pinned !== (olds as AppProps).name && pinned !== undefined) {
              if (!isResolved(pinned) || pinned !== output.name) {
                return { action: "replace" } as const;
              }
            }
            if (!isResolved(news)) {
              return { action: "update" } as const;
            }
            const props = news as unknown as Resolved;
            return sameConfig(configOf(props), configOfAttributes(output)) &&
              artifactOf(props) === output.artifact &&
              secretsDigest(secretsOf(props)) === output.secrets &&
              !output.revokePending
              ? ({ action: "noop" } as const)
              : ({ action: "update" } as const);
          }).pipe(Effect.tap(() => refuseUnsupported(client))),
        reconcile: Effect.fn(function* ({ id, fqn, instanceId, news, output }) {
          const props = news as unknown as Resolved;
          const name = output?.name ?? (yield* nameOf(id, instanceId, props));
          const config = configOf(props);
          // What organismd holds now: nothing for a create, else the last
          // configuration applied.
          let current: Config | undefined = output && configOfAttributes(output);
          let created = false;
          if (output === undefined) {
            const owner = yield* ownerOf(fqn, instanceId);
            const createdView = yield* client
              .createApp({
                name,
                owner,
                hosts: config.hosts,
                // organismd refuses fields it doesn't know, so unset
                // settings are left out.
                ...(config.memoryMb === undefined ? {} : { memoryMb: config.memoryMb }),
                ...(config.placementWeight === undefined
                  ? {}
                  : { placementWeight: config.placementWeight }),
                ...(Object.keys(config.env).length === 0 ? {} : { env: config.env }),
                ...(config.tailscaleTags === undefined
                  ? {}
                  : { tailscale: { tags: config.tailscaleTags } }),
              })
              .pipe(
                Effect.map(() => true),
                Effect.catchIf(
                  (error) => error.status === 409,
                  (error) =>
                    // An earlier attempt of this same create may have made
                    // the App and lost the response; that App is ours.
                    owned(name, fqn, instanceId).pipe(
                      Effect.flatMap((view) =>
                        view === undefined
                          ? Effect.fail(
                              new AppConflictError({
                                message: `Organism: App ${id} can't use the name ${name}: ${error.message}. Pick another \`name\`, or leave it unset so each stage gets its own App.`,
                              }),
                            )
                          : Effect.sync(() => {
                              current = configOfView(view);
                              return false;
                            }),
                      ),
                    ),
                ),
              );
            created = createdView;
          }
          if (current !== undefined && !sameConfig(config, current)) {
            yield* client.updateApp(name, {
              hosts: config.hosts,
              // null clears a limit an earlier deploy set.
              memoryMb: config.memoryMb ?? null,
              placementWeight: config.placementWeight ?? null,
              env: config.env,
              // null returns the service to the daemon's default tags.
              tailscale: config.tailscaleTags === undefined ? null : { tags: config.tailscaleTags },
            });
          }

          // Brokered secrets and the App tokens that fetch them (ADR 0005)
          // follow the Commit; see `commit.ts`.
          const committed = yield* commitWorker(
            client,
            name,
            { artifact: artifactOf(props), secrets: secretsOf(props) },
            output,
            // A first Commit that fails leaves no App behind, so a retry can
            // create it again under the same name.
            created ? client.deleteApp(name).pipe(Effect.ignore) : Effect.void,
          );

          const { service: tailscale, port } = yield* settledService(name);
          const notice = serviceNotice(id, tailscale);
          if (notice !== undefined) {
            yield* Effect.logWarning(notice);
          }
          const attributes: AppAttributes = {
            name,
            ...config,
            ...committed,
            tailscale,
            port,
            url: urlOf(tailscale, port),
            urls: urlsOf(config.hosts, tailscale),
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
        secrets: undefined,
        revokePending: false,
        tailscale: undefined,
        port: undefined,
        url: props.worker.url,
        urls: props.worker.urls,
      };
      return attributes;
    }),
    delete: () => Effect.void,
  });
