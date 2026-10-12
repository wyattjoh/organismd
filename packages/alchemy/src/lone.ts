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
   * The Worker's public hostnames that Commit gave it (`domain`), and their
   * URLs, absent when it gave none.
   */
  public?: { hostnames: string[]; urls: string[] } | undefined;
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
 * The Worker's public hostnames: Cloudflare's `domain` name, then its
 * aliases, each normalized as organismd normalizes it (lowercased, without a
 * trailing dot) and listed once.
 */
export const hostnamesOf = (domain: Cloudflare.WorkerProps["domain"]): string[] => {
  if (domain === undefined || domain === null) {
    return [];
  }
  const named = typeof domain === "string" ? [domain] : [domain.name, ...(domain.aliases ?? [])];
  return [...new Set(named.map((hostname) => hostname.toLowerCase().replace(/\.$/, "")))];
};

/**
 * Why the Organism `status` describes can't serve `hostnames`, or
 * `undefined` when it can: each must be exactly one label under one of its
 * public domains, which their wildcard DNS records and certificates cover.
 */
export const hostnamesRefusal = (
  hostnames: readonly string[],
  status: Pick<Client.Status, "public">,
): string | undefined => {
  if (hostnames.length === 0) {
    return undefined;
  }
  const domains = status.public?.enabled === true ? status.public.domains : [];
  if (domains.length === 0) {
    return "`domain` needs the Organism's public endpoint, which it doesn't run; remove `domain` or configure organismd's `public` section";
  }
  // organismd's domains have at least two labels, so a hostname without a
  // dot, which this reads as its own parent, is under none of them.
  const outside = hostnames.find(
    (hostname) => !domains.includes(hostname.slice(hostname.indexOf(".") + 1)),
  );
  return outside === undefined
    ? undefined
    : `\`domain\`: ${outside} is not one label under a public domain of this Organism (${domains.join(", ")})`;
};

const sameHostnames = (a: readonly string[], b: readonly string[]) =>
  a.length === b.length && a.every((hostname, index) => hostname === b[index]);

/**
 * Whether the Worker's own App needs a Commit for its exposure or a token
 * cleanup, beside any change to its Artifact.
 */
export const ownAppChanged = (
  props: Pick<Cloudflare.WorkerProps, "workersDev" | "domain">,
  previous: OwnApp | undefined,
) =>
  previous === undefined ||
  previous.workersDev !== workersDevOf(props) ||
  !sameHostnames(previous.public?.hostnames ?? [], hostnamesOf(props.domain)) ||
  previous.revokePending;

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
 *   Brokered secrets, `workersDev` and public hostnames ({@link hostnamesOf}).
 * @param previous - The Worker's `organism` attribute from its last deploy.
 * @returns The Worker's new `organism` attribute, its `url`, `urls` and
 *   `domain`.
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
    hostnames: string[];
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
          public: worker.hostnames.length === 0 ? null : { hostnames: worker.hostnames },
        },
      ],
      secrets: worker.secrets,
      defaultScript: worker.script,
      exposureChanged:
        previous !== undefined &&
        (previous.workersDev !== worker.workersDev ||
          !sameHostnames(previous.public?.hostnames ?? [], worker.hostnames)),
    },
    previous === undefined ? undefined : committedOf(previous),
    // A first Commit that fails leaves no App behind, so a retry can create
    // it again under the same name.
    created ? client.deleteApp(app).pipe(Effect.ignore) : Effect.void,
  );
  const ownIn = (view: Client.AppView | undefined) =>
    view?.workers?.find((own) => own.script === worker.script);
  const serviceIn = (view: Client.AppView | undefined) => oneServiceOf(ownIn(view)?.service);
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
  // A Worker still waiting on a Container's settings Committed nothing.
  const waiting = worker.artifact === undefined;
  const hostnames = waiting ? (previous?.public?.hostnames ?? []) : worker.hostnames;
  const endpoint =
    hostnames.length === 0
      ? undefined
      : {
          hostnames,
          urls: ownIn(view)?.public?.urls ?? hostnames.map((hostname) => `https://${hostname}`),
        };
  const urls = [...(endpoint?.urls ?? []), service?.url, loopback].filter(
    (url) => url !== undefined,
  );
  const own: OwnApp = {
    app,
    anchor: true,
    version: committed.version,
    port,
    service,
    public: endpoint,
    artifact: committed.artifact,
    workersDev: waiting ? previous?.workersDev : worker.workersDev,
    secrets: committed.secrets,
    revokePending: committed.revokePending,
  };
  const [name, ...aliases] = hostnames;
  return {
    organism: own,
    url: urls[0],
    urls,
    domain: name === undefined ? undefined : { name, aliases, redirects: [] },
  };
});
