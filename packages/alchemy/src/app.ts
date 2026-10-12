// `Organism.App`: the organism-only settings of one App (resources, env,
// Tailscale Service tags, public endpoint, Worker Services) and the Workers it
// serves: its Primary Worker and the Co-hosted Workers it binds, behind a
// generated router when there is more than one. Create and update apply the
// configuration, then Commit the Workers' Artifacts; delete removes the App
// and its Prefix (ADR 0007).
import type * as Cloudflare from "alchemy/Cloudflare";
import { isResolved } from "alchemy/Diff";
import type { PropsInput } from "alchemy/Input";
import * as Provider from "alchemy/Provider";
import { Resource } from "alchemy/Resource";
import { Stack } from "alchemy/Stack";
import * as Data from "effect/Data";
import * as Effect from "effect/Effect";
import * as Redacted from "effect/Redacted";
import {
  APP_TYPE,
  appWorkersOf,
  primaryWorkerOf,
  refuseUnsupported,
  refuseUnsupportedIfDeclared,
  UnsupportedWorkerError,
} from "./checks.ts";
import * as Client from "./client.ts";
import { commitWorkers, isCommitted } from "./commit.ts";
import { secretsDigest } from "./env.ts";
import { defaultScriptName } from "./name.ts";
import { ROUTER_SCRIPT, type Routes, routerArtifact } from "./router.ts";

/**
 * The props of an {@link App}.
 */
export type AppProps = {
  /**
   * The App's Primary Worker. Every Worker of the stack it reaches through
   * service bindings, transitively, is Committed with it as a Co-hosted
   * Worker.
   */
  worker: Cloudflare.Worker;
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
   * The App's public endpoint, served through the Organism's Cloudflare
   * Tunnel. Setting it on an Organism without a `public` config section is
   * refused.
   */
  public?: {
    /**
     * The App's public hostname, exactly one label under one of the
     * Organism's `public.domains`. Unset means `<app name>.<first domain>`.
     */
    hostname?: string;
  };
  /**
   * The App's Worker Services, by Service name: each of the App's Workers
   * named here gets a Service name of its own, as each Cloudflare Worker has
   * its own URL. On an Organism with Tailscale each is a Tailscale Service,
   * `svc:<name>`, beside the App's own, carrying the App's service tags;
   * without one, the name only routes. A request whose Host starts with the
   * name (`<name>.<tailnet>.ts.net`) reaches its Worker; every other request
   * reaches the Primary Worker. Each name is unique across the Organism's
   * Apps and their Worker Services.
   *
   * @example
   * ```ts
   * yield* Organism.App("Shop", { worker: api, workerServices: { greeter } });
   * ```
   */
  workerServices?: Record<string, Cloudflare.Worker>;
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
  memoryMb: number | undefined;
  placementWeight: number | undefined;
  env: Record<string, string>;
  /**
   * The tags the App's service carries in place of the daemon's default, if
   * the App sets any.
   */
  tailscaleTags: string[] | undefined;
  /**
   * The App's own public endpoint setting, if it has one.
   */
  public: AppPublic | undefined;
  /**
   * The Service names of the App's Worker Services, if it has any.
   */
  workerServices?: string[] | undefined;
  /**
   * The router the App last Committed, when it has more than one Worker: its
   * Artifact and a digest of what was staged.
   */
  router?: { artifact: string; digest: string } | undefined;
  /**
   * The Primary Worker's Artifact the App last Committed.
   */
  artifact: string | undefined;
  /**
   * Every Worker's Artifact the App last Committed, Co-hosted Workers
   * first, callees before callers, then the Primary Worker's, and last its
   * router's, if it has one.
   */
  artifacts?: string[] | undefined;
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
   * Organism with Tailscale, with its Worker Services'.
   */
  tailscale: (AppService & { workerServices?: AppService[] }) | undefined;
  /**
   * The public port of the App's Node on loopback, for an external ingress
   * to follow, as of the last deploy; a Roll moves it, so read the current
   * port from `GET /apps/{name}`.
   */
  port: number | undefined;
  /**
   * The service's `https://` URL on an Organism with Tailscale, else
   * `http://127.0.0.1:<port>` as of the last deploy.
   */
  url: string | undefined;
  /**
   * The App's public hostname as organismd last reported it, when it has a
   * public endpoint and organismd reports the hostname.
   */
  publicHostname: string | undefined;
  /**
   * `https://<publicHostname>`, as organismd last reported it.
   */
  publicUrl: string | undefined;
};

/**
 * An App's own public endpoint setting.
 */
export type AppPublic = {
  /**
   * The hostname the App asks for; unset asks for organismd's default.
   */
  hostname: string | undefined;
};

/**
 * An App's public endpoint, as organismd reports it.
 */
export type AppPublicEndpoint = {
  hostname: string | undefined;
  url: string | undefined;
};

/**
 * One of an App's Tailscale Services, as organismd reports it.
 */
export type AppService = {
  /**
   * `svc:<app name>`, or `svc:<name>` for a Worker Service.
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
 * The props an App's resource records: its {@link AppProps} and the
 * Co-hosted Workers `Organism.App` found for it, which it Commits in this
 * order, callees before callers.
 */
type AppResourceProps = AppProps & { cohosted?: Cloudflare.Worker[] };

/**
 * An App an Organism runs: one Node, one Prefix, and its Tailscale Service.
 */
export type App = Resource<
  typeof APP_TYPE,
  AppResourceProps,
  AppAttributes,
  never,
  Cloudflare.Providers
>;

/**
 * The App resource itself, which its providers register for.
 */
export const AppResource = Resource<App>(APP_TYPE);

/**
 * Declares an App serving `worker` as its Primary Worker, with every Worker
 * of the stack it reaches through service bindings (`bindWorker`, or a
 * Worker in `env`), transitively, as its Co-hosted Workers. Those bindings
 * are read as the App is declared, so declare it after its Workers.
 *
 * @example
 * ```ts
 * const api = yield* Api;
 * const app = yield* Organism.App("Shop", { worker: api });
 * ```
 */
export const App = (id: string, props: PropsInput<AppProps>) =>
  Effect.gen(function* () {
    const stack = yield* Stack;
    const primary = primaryWorkerOf({ Props: props });
    const cohosted =
      primary === undefined
        ? []
        : appWorkersOf(stack, primary)
            .slice(0, -1)
            .map((fqn) => stack.resources[fqn] as unknown as Cloudflare.Worker);
    return yield* AppResource(id, { ...props, cohosted } as PropsInput<AppResourceProps>);
  });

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
 * The resolved props: each Worker reference arrives as its attributes.
 */
type Resolved = Omit<AppProps, "worker" | "workerServices"> & {
  worker: WorkerAttributes;
  workerServices?: Record<string, WorkerAttributes>;
  cohosted?: WorkerAttributes[];
};

export const oneServiceOf = (view: Client.ServiceView | undefined): AppService | undefined =>
  view?.service === undefined || view.state === undefined
    ? undefined
    : {
        service: view.service,
        url: view.url ?? undefined,
        state: view.state,
        error: view.error ?? undefined,
      };

/**
 * The App's service, with its Worker Services' when it has any, from
 * organismd's view of it, or `undefined` on an Organism without Tailscale.
 */
export const serviceOf = (
  view: Client.AppView | undefined,
): AppAttributes["tailscale"] | undefined => {
  const service = oneServiceOf(view?.tailscale);
  if (service === undefined) {
    return undefined;
  }
  const workerServices = (view?.tailscale?.workerServices ?? []).flatMap(
    (worker) => oneServiceOf(worker) ?? [],
  );
  return workerServices.length === 0 ? service : { ...service, workerServices };
};

/**
 * Each of the App's services: its own, then its Worker Services'.
 */
const servicesOf = (service: AppAttributes["tailscale"]) =>
  service === undefined ? [] : [service, ...(service.workerServices ?? [])];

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
 * The App's public endpoint from organismd's view of it. organismd reports
 * the effective `hostname` and `url` once it serves public endpoints; until
 * then the view echoes only the App's own setting, so an App that asks for
 * the default hostname reads both as `undefined` here rather than this
 * provider guessing organismd's default.
 */
export const publicEndpointOf = (view: Client.AppView | undefined): AppPublicEndpoint => {
  const hostname = view?.public?.hostname ?? undefined;
  const url = view?.public?.url ?? (hostname === undefined ? undefined : `https://${hostname}`);
  return { hostname, url };
};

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

/**
 * A list, or `undefined` for an empty one, so an App without Worker
 * Services keeps the configuration it had before them.
 */
const listOrUndefined = (list: string[] | undefined) =>
  list === undefined || list.length === 0 ? undefined : list;

const configOf = (props: Resolved) => ({
  memoryMb: props.memoryMb,
  placementWeight: props.placementWeight,
  env: props.env ?? {},
  tailscaleTags: props.tailscale?.tags,
  public: props.public === undefined ? undefined : { hostname: props.public.hostname },
  workerServices: listOrUndefined(Object.keys(props.workerServices ?? {})),
});

export type Config = ReturnType<typeof configOf>;

const sameConfig = (a: Config, b: Config) => JSON.stringify(a) === JSON.stringify(b);

/**
 * The App's `public` field as organismd takes it: `{}` asks for the default
 * hostname, and `null` (in an update) removes the endpoint.
 */
const publicField = (setting: AppPublic | undefined) => {
  if (setting === undefined) {
    return null;
  }
  return setting.hostname === undefined ? {} : { hostname: setting.hostname };
};

/**
 * The body of the `POST /apps` that creates the App `name` with `config`.
 * organismd refuses fields it doesn't know, so unset settings are left out.
 */
export const createBody = (name: string, owner: string, config: Config) => ({
  name,
  owner,
  ...(config.memoryMb === undefined ? {} : { memoryMb: config.memoryMb }),
  ...(config.placementWeight === undefined ? {} : { placementWeight: config.placementWeight }),
  ...(Object.keys(config.env).length === 0 ? {} : { env: config.env }),
  ...(config.tailscaleTags === undefined ? {} : { tailscale: { tags: config.tailscaleTags } }),
  ...(config.public === undefined ? {} : { public: publicField(config.public) }),
  ...(config.workerServices === undefined ? {} : { workerServices: config.workerServices }),
});

/**
 * The body of the `PATCH /apps/{name}` that applies `config` to an App.
 */
export const updateBody = (config: Config) => ({
  // null clears a limit an earlier deploy set.
  memoryMb: config.memoryMb ?? null,
  placementWeight: config.placementWeight ?? null,
  env: config.env,
  // null returns the service to the daemon's default tags.
  tailscale: config.tailscaleTags === undefined ? null : { tags: config.tailscaleTags },
  // null removes the public endpoint.
  public: publicField(config.public),
  workerServices: config.workerServices ?? [],
});

const configOfAttributes = (attributes: AppAttributes): Config => ({
  memoryMb: attributes.memoryMb,
  placementWeight: attributes.placementWeight,
  env: attributes.env,
  tailscaleTags: attributes.tailscaleTags,
  public: attributes.public,
  workerServices: listOrUndefined(attributes.workerServices),
});

/**
 * The App's Workers in Commit order: its Co-hosted Workers, callees before
 * callers, then its Primary Worker.
 */
const workersOf = (props: Resolved) => [...(props.cohosted ?? []), props.worker];

/**
 * Each Worker's Artifact and script name, in Commit order.
 */
const workerArtifactsOf = (props: Resolved) =>
  workersOf(props).map((worker) => ({ artifact: worker.hash?.bundle, script: worker.workerName }));

/**
 * Where the App's router sends requests and which crons it fires on which
 * Worker, or `undefined` for an App with one Worker, which needs no router.
 */
export const routesOf = (props: Resolved): Routes | undefined =>
  (props.cohosted ?? []).length === 0
    ? undefined
    : {
        primary: props.worker.workerName,
        workerServices: Object.fromEntries(
          Object.entries(props.workerServices ?? {}).map(([name, worker]) => [
            name,
            worker.workerName,
          ]),
        ),
        crons: Object.fromEntries(
          workersOf(props)
            .filter((worker) => (worker.crons ?? []).length > 0)
            .map((worker) => [worker.workerName, worker.crons ?? []]),
        ),
      };

/**
 * Why the App can't be routed as resolved, or `undefined` when it can: no
 * Worker of a routed App may take the router's script, nor may the App its
 * name, and each Worker Service must name one of the App's Workers.
 */
const routedRefusal = (name: string, props: Resolved) => {
  const scripts = workersOf(props).map((worker) => worker.workerName);
  for (const [service, worker] of Object.entries(props.workerServices ?? {})) {
    if (service === name) {
      return `Organism: App ${name}'s Worker Service ${service} is the App's own name, whose Tailscale Service, svc:${name}, is the App's; choose another name`;
    }
    if (!scripts.includes(worker.workerName)) {
      return `Organism: App ${name}'s Worker Service ${service} names Worker ${worker.workerName}, which isn't one of the App's Workers; name its Primary Worker or a Worker it binds`;
    }
  }
  if (routesOf(props) === undefined) {
    return undefined;
  }
  if (name === ROUTER_SCRIPT || scripts.includes(ROUTER_SCRIPT)) {
    return `Organism: App ${name} has more than one Worker, so its router deploys under the script ${ROUTER_SCRIPT}, which neither the App nor one of its Workers may be named; rename it`;
  }
  return undefined;
};

/**
 * The App's Brokered secrets (ADR 0005): every one of its Workers', which
 * each Worker's provider hands over as a `Redacted` attribute. organismd
 * keeps one set per App, and each Worker reads only the names it declares,
 * so two Workers may share a name only with the same value.
 */
const secretsOf = (props: Resolved) =>
  Effect.gen(function* () {
    const secrets: Record<string, string> = {};
    const setBy: Record<string, string> = {};
    for (const worker of workersOf(props)) {
      const own = Redacted.isRedacted(worker.secrets)
        ? (Redacted.value(worker.secrets) as Record<string, string>)
        : {};
      for (const [secret, value] of Object.entries(own)) {
        const other = setBy[secret];
        if (other !== undefined && secrets[secret] !== value) {
          return yield* new UnsupportedWorkerError({
            message: `Organism: Workers ${other} and ${worker.workerName} give the secret ${secret} different values, but an App's Workers share one set of Brokered secrets; give them one value or different names`,
          });
        }
        secrets[secret] = value;
        setBy[secret] = worker.workerName;
      }
    }
    return secrets;
  });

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
export const ownerOf = Effect.fn(function* (fqn: string, instanceId: string) {
  const stack = yield* Stack;
  return `alchemy:${stack.name}/${stack.stage}/${fqn}/${instanceId}`;
});

/**
 * The App named `name` if the resource instance `fqn`/`instanceId` created
 * it.
 */
const owned = Effect.fn(function* (
  client: Client.Client,
  name: string,
  fqn: string,
  instanceId: string,
) {
  const view = yield* client.getApp(name);
  const owner = yield* ownerOf(fqn, instanceId);
  return view?.owner === owner ? view : undefined;
});

/**
 * Creates the App `name` with `config` for the resource `id`. An App the
 * resource instance already owns under the name is adopted instead: an
 * earlier attempt of this same create may have made it and lost the
 * response. `current` is what organismd holds for an adopted App, and
 * `undefined` for one this call created.
 */
export const createOrAdopt = Effect.fn(function* (
  client: Client.Client,
  id: string,
  fqn: string,
  instanceId: string,
  name: string,
  config: Config,
) {
  const owner = yield* ownerOf(fqn, instanceId);
  return yield* client.createApp(createBody(name, owner, config)).pipe(
    Effect.as({ created: true, current: undefined as Config | undefined }),
    Effect.catchIf(
      (error) => error.status === 409,
      (error) =>
        owned(client, name, fqn, instanceId).pipe(
          Effect.flatMap((view) =>
            view === undefined
              ? Effect.fail(
                  new AppConflictError({
                    message: `Organism: App ${id} can't use the name ${name}: ${error.message}. Pick another \`name\`, or leave it unset so each stage gets its own App.`,
                  }),
                )
              : Effect.succeed({ created: false, current: configOfView(view) }),
          ),
        ),
    ),
  );
});

/**
 * The App `name`'s view once organismd knows the URLs of the services
 * `servicesIn` picks from it and none is `defining` or `awaitingApproval`,
 * or as it stands after {@link SERVICE_SETTLE_MS}. A service that never
 * serves doesn't fail the deploy.
 */
export const settledView = Effect.fn(function* (
  client: Client.Client,
  name: string,
  servicesIn: (view: Client.AppView | undefined) => AppService[],
) {
  let view = yield* client.getApp(name);
  const unsettled = () =>
    servicesIn(view).some((service) => service.url === undefined || UNSETTLED.has(service.state));
  for (let waited = 0; unsettled() && waited < SERVICE_SETTLE_MS; waited += SERVICE_POLL_MS) {
    yield* Effect.sleep(SERVICE_POLL_MS);
    view = yield* client.getApp(name);
  }
  return view;
});

/**
 * The configuration organismd reports for an App. Settings it doesn't report
 * read as unset.
 */
const configOfView = (view: Client.AppView): Config => ({
  memoryMb: view.memoryMb ?? undefined,
  placementWeight: view.placementWeight ?? undefined,
  env: view.env ?? {},
  tailscaleTags: view.tailscale?.tags,
  // Once organismd reports the effective hostname, an adopted App asking for
  // the default reads as pinning it, which only costs one extra update.
  public: view.public === undefined ? undefined : { hostname: view.public.hostname ?? undefined },
  workerServices: listOrUndefined(view.workerServices),
});

/**
 * Attributes for an App found on organismd rather than created by this run.
 * The Artifact is unknown, so the next reconcile Commits again.
 */
const attributesOfView = (view: Client.AppView): AppAttributes => {
  const config = configOfView(view);
  const tailscale = serviceOf(view);
  const endpoint = publicEndpointOf(view);
  return {
    name: view.name,
    ...config,
    tailscale,
    publicHostname: endpoint.hostname,
    publicUrl: endpoint.url,
    artifact: undefined,
    artifacts: undefined,
    router: undefined,
    version: view.version ?? undefined,
    // Unknown too, so the next reconcile stores the secrets again.
    secrets: undefined,
    revokePending: false,
    port: view.port,
    url: urlOf(tailscale, view.port),
  };
};

/**
 * The live App provider, backed by organismd's API.
 */
export const AppLive = () =>
  Provider.effect(
    AppResource,
    Effect.gen(function* () {
      const client = yield* Client.fromEnv().pipe(Effect.orDie);

      /**
       * The App's services once settled ({@link settledView}), with its
       * Node's port as of then. The App's public endpoint comes from the
       * same view.
       */
      const settledService = Effect.fn(function* (name: string) {
        const view = yield* settledView(client, name, (view) => servicesOf(serviceOf(view)));
        return { service: serviceOf(view), port: view?.port, endpoint: publicEndpointOf(view) };
      });

      return {
        stables: ["name"],
        // Recovers a create that was interrupted after organismd made the
        // App, for a retried deploy and for a destroy alike. Only an App this
        // resource instance owns is reported; any other App under the name
        // reads as absent, so a create still refuses it and a destroy never
        // deletes it.
        read: Effect.fn(function* ({ id, fqn, instanceId, olds, output }) {
          yield* refuseUnsupportedIfDeclared(fqn);
          const props = olds as { name?: unknown };
          if (output === undefined && props.name !== undefined && typeof props.name !== "string") {
            return undefined;
          }
          const name =
            output?.name ??
            (yield* nameOf(id, instanceId, { name: props.name as string | undefined }));
          const view = yield* owned(client, name, fqn, instanceId);
          return view === undefined ? undefined : attributesOfView(view);
        }),
        diff: ({ olds, news, output }) =>
          Effect.gen(function* () {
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
            const routes = routesOf(props);
            // The router is staged only by a reconcile; it is unchanged when
            // its digest is.
            const router =
              routes === undefined
                ? output.router === undefined
                : routerArtifact(routes).digest === output.router?.digest;
            return sameConfig(configOf(props), configOfAttributes(output)) &&
              router &&
              isCommitted(
                [
                  ...workerArtifactsOf(props).map((worker) => worker.artifact),
                  ...(routes === undefined ? [] : [output.router?.artifact]),
                ],
                output,
              ) &&
              secretsDigest(yield* secretsOf(props)) === output.secrets &&
              !output.revokePending
              ? ({ action: "noop" } as const)
              : ({ action: "update" } as const);
          }).pipe(Effect.tap(() => refuseUnsupported())),
        reconcile: Effect.fn(function* ({ id, fqn, instanceId, news, output }) {
          const props = news as unknown as Resolved;
          const name = output?.name ?? (yield* nameOf(id, instanceId, props));
          const refusal = routedRefusal(name, props);
          if (refusal !== undefined) {
            return yield* new UnsupportedWorkerError({ message: refusal });
          }
          const config = configOf(props);
          // What organismd holds now: nothing for a create, else the last
          // configuration applied.
          const { created, current } =
            output === undefined
              ? yield* createOrAdopt(client, id, fqn, instanceId, name, config)
              : { created: false, current: configOfAttributes(output) };
          // Worker Services the App drops go before the Commit, which may
          // drop the router reaching them, and ones it adds after it, once
          // that router is deployed, so no Service routes to the wrong Worker.
          const kept = (current?.workerServices ?? []).filter((service) =>
            config.workerServices?.includes(service),
          );
          const before = { ...config, workerServices: listOrUndefined(kept) };
          if (current !== undefined && !sameConfig(before, current)) {
            yield* client.updateApp(name, { ...updateBody(config), workerServices: kept });
          }

          // The router is staged each reconcile, which costs nothing when its
          // content-addressed Artifact is already there.
          const routes = routesOf(props);
          const built = routes === undefined ? undefined : routerArtifact(routes);
          const router =
            built === undefined
              ? undefined
              : { artifact: yield* client.stage(built.artifact), digest: built.digest };

          // Brokered secrets and the App tokens that fetch them (ADR 0005)
          // follow the Commit, which carries every Worker of the App; see
          // `commit.ts`.
          const committed = yield* commitWorkers(
            client,
            name,
            {
              workers: [
                ...workerArtifactsOf(props),
                ...(router === undefined
                  ? []
                  : [{ artifact: router.artifact, router: true as const }]),
              ],
              secrets: yield* secretsOf(props),
            },
            output,
            // A first Commit that fails leaves no App behind, so a retry can
            // create it again under the same name.
            created ? client.deleteApp(name).pipe(Effect.ignore) : Effect.void,
          );

          if (current !== undefined && !sameConfig(before, config)) {
            yield* client.updateApp(name, { workerServices: config.workerServices ?? [] });
          }

          const { service: tailscale, port, endpoint } = yield* settledService(name);
          for (const service of servicesOf(tailscale)) {
            const notice = serviceNotice(id, service);
            if (notice !== undefined) {
              yield* Effect.logWarning(notice);
            }
          }
          const attributes: AppAttributes = {
            name,
            ...config,
            ...committed,
            router,
            tailscale,
            port,
            url: urlOf(tailscale, port),
            publicHostname: endpoint.hostname,
            publicUrl: endpoint.url,
          };
          return attributes;
        }),
        // An App someone took over, such as a Worker deployed with `--adopt`
        // once the stack moved off `Organism.App`, is theirs now and stays.
        // Its owner alone can't tell, since a `renamedFrom` rename keeps the
        // owner naming the App's former FQN.
        delete: Effect.fn(function* ({ fqn, instanceId, output }) {
          const view = yield* client.getApp(output.name);
          if (
            view?.previousOwner !== undefined &&
            view.owner !== (yield* ownerOf(fqn, instanceId))
          ) {
            return;
          }
          yield* client.deleteApp(output.name);
        }),
      };
    }),
  );

/**
 * The App under `alchemy dev`: there is no organismd, so the App only
 * reports the local Worker's URL.
 */
export const AppLocal = () =>
  Provider.succeed(AppResource, {
    reconcile: Effect.fn(function* ({ id, instanceId, news }) {
      const props = news as unknown as Resolved;
      const config = configOf(props);
      const attributes: AppAttributes = {
        name: yield* nameOf(id, instanceId, props),
        ...config,
        artifact: undefined,
        artifacts: undefined,
        router: undefined,
        version: undefined,
        secrets: undefined,
        revokePending: false,
        tailscale: undefined,
        port: undefined,
        url: props.worker.url,
        publicHostname: undefined,
        publicUrl: undefined,
      };
      return attributes;
    }),
    delete: () => Effect.void,
  });
