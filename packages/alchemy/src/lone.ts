// A lone Worker as its own App: a Worker no `Organism.App` serves and that
// no service binding joins to another Worker is its App's only Worker, as a
// Cloudflare Worker is its own deploy unit. Its provider creates the App
// under its script name, Commits it with the Worker's own exposure, and
// reports the App's URLs as the Worker's.
import type * as Cloudflare from "alchemy/Cloudflare";
import * as Effect from "effect/Effect";
import {
  type AppService,
  type Config,
  createOrAdopt,
  oneServiceOf,
  serviceNotice,
  settledView,
} from "./app.ts";
import type * as Client from "./client.ts";
import { type Committed, commitWorkers } from "./commit.ts";

/**
 * The `organism` attribute of a Worker that is its own App.
 */
export type OwnApp = {
  /**
   * The App's name, which is also its Prefix: the Worker's script name when
   * the App was created.
   */
  app: string;
  /**
   * Whether this Worker is its App's anchor, whose destroy deletes the App.
   */
  anchor: boolean;
  /**
   * The App's Version after its last Commit.
   */
  version: string | undefined;
  /**
   * The public port of the App's Node on loopback, as of the last Commit.
   */
  port: number | undefined;
  /**
   * The Worker's own Tailscale Service, if it has one on an Organism with
   * Tailscale.
   */
  service?: AppService | undefined;
  /**
   * The Worker's Artifact the App last Committed.
   */
  artifact: string | undefined;
  /**
   * Whether that Commit gave the Worker its own Service (`workersDev`).
   */
  workersDev: boolean | undefined;
  /**
   * A digest of the Brokered secrets last stored with organismd, if any.
   */
  secrets: string | undefined;
  /**
   * Whether revoking superseded App tokens failed; the next deploy retries
   * it.
   */
  revokePending: boolean;
};

/**
 * Whether the Worker has its own Service: Cloudflare's `workersDev`, on
 * unless set to `false` or `{ enabled: false }`.
 */
export const workersDevOf = (props: Pick<Cloudflare.WorkerProps, "workersDev">) =>
  typeof props.workersDev === "object"
    ? props.workersDev.enabled !== false
    : props.workersDev !== false;

/**
 * Whether the Worker's own App needs a Commit for its exposure or a token
 * cleanup, beside any change to its Artifact.
 */
export const ownAppChanged = (
  props: Pick<Cloudflare.WorkerProps, "workersDev">,
  previous: OwnApp | undefined,
) =>
  previous === undefined || previous.workersDev !== workersDevOf(props) || previous.revokePending;

/**
 * What the App last Committed, as {@link commitWorkers} reads it.
 */
const committedOf = (own: OwnApp): Committed => ({
  artifact: own.artifact,
  artifacts: own.artifact === undefined ? undefined : [own.artifact],
  version: own.version,
  secrets: own.secrets,
  revokePending: own.revokePending,
});

/**
 * An App with every setting left to organismd.
 */
const DEFAULT_CONFIG: Config = {
  memoryMb: undefined,
  placementWeight: undefined,
  env: {},
  tailscaleTags: undefined,
  public: undefined,
  workerServices: undefined,
};

/**
 * Deploys a lone Worker as its own App: creates the App under its script
 * name on the first deploy, then Commits the Worker's Artifact under that
 * script with its own Service when `workersDev` is on, and reads its
 * Service and Node port back once settled.
 *
 * @param client - The organismd client.
 * @param worker - The Worker's logical ID, FQN, instance ID, script name,
 *   staged Artifact (unknown while it waits on a Container's settings),
 *   Brokered secrets and `workersDev`.
 * @param previous - The Worker's `organism` attribute from its last deploy.
 * @returns The Worker's new `organism` attribute, its `url` and its `urls`.
 */
export const deployOwnApp = Effect.fn("Organism.deployOwnApp")(function* (
  client: Client.Client,
  worker: {
    id: string;
    fqn: string;
    instanceId: string;
    script: string;
    artifact: string | undefined;
    secrets: Record<string, string>;
    workersDev: boolean;
  },
  previous: OwnApp | undefined,
) {
  const app = previous?.app ?? worker.script;
  const { created } =
    previous === undefined
      ? yield* createOrAdopt(client, worker.id, worker.fqn, worker.instanceId, app, DEFAULT_CONFIG)
      : { created: false };
  const committed = yield* commitWorkers(
    client,
    app,
    {
      workers: [
        {
          artifact: worker.artifact,
          script: worker.script,
          service: worker.workersDev ? {} : null,
          public: null,
        },
      ],
      secrets: worker.secrets,
      defaultScript: worker.script,
      exposureChanged: previous !== undefined && previous.workersDev !== worker.workersDev,
    },
    previous === undefined ? undefined : committedOf(previous),
    // A first Commit that fails leaves no App behind, so a retry can create
    // it again under the same name.
    created ? client.deleteApp(app).pipe(Effect.ignore) : Effect.void,
  );
  const serviceIn = (view: Client.AppView | undefined) =>
    oneServiceOf(view?.workers?.find((own) => own.script === worker.script)?.service);
  const view = yield* settledView(client, app, (view) => {
    const service = serviceIn(view);
    return service === undefined ? [] : [service];
  });
  const service = serviceIn(view);
  const notice = serviceNotice(worker.id, service);
  if (notice !== undefined) {
    yield* Effect.logWarning(notice);
  }
  const port = view?.port;
  const loopback = port === undefined ? undefined : `http://127.0.0.1:${port}`;
  const urls = [service?.url, loopback].filter((url) => url !== undefined);
  const own: OwnApp = {
    app,
    anchor: true,
    version: committed.version,
    port,
    service,
    artifact: committed.artifact,
    // A Worker still waiting on a Container's settings Committed nothing.
    workersDev: worker.artifact === undefined ? previous?.workersDev : worker.workersDev,
    secrets: committed.secrets,
    revokePending: committed.revokePending,
  };
  return { organism: own, url: urls[0], urls };
});
