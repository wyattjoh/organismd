// Workers as their own App: the Workers a stack joins through service
// bindings, a component (`componentOf` in `checks.ts`), are one App, as a
// Cloudflare Worker and the Workers it binds share one account. The App is
// named once, after its anchor's script name, and keeps that name, which
// every member records. Each member's provider stages its Artifact; the
// component's root, which reconciles after every Worker it binds, creates
// the App and Commits every member at once, each under its own script with
// its own exposure, behind a router when there is more than one.
import type * as Cloudflare from "alchemy/Cloudflare";
import * as Effect from "effect/Effect";
import * as Redacted from "effect/Redacted";
import {
  type AppService,
  type Config,
  createOrAdopt,
  oneServiceOf,
  serviceNotice,
  settledView,
} from "./app.ts";
import { UnsupportedWorkerError } from "./checks.ts";
import type * as Client from "./client.ts";
import { type Committed, commitWorkers } from "./commit.ts";
import { routerArtifact } from "./router.ts";

/**
 * The `organism` attribute of a Worker that is a member of its own App.
 */
export type OwnApp = {
  /**
   * The App's name, which is also its Prefix: its anchor's script name when
   * the App was created. A member that reconciled before its App was named
   * on a first deploy records it on its next reconcile.
   */
  app: string | undefined;
  /**
   * Whether this Worker is its App's anchor: its script answers Hosts naming
   * no Worker, and its destroy deletes the App.
   */
  anchor: boolean;
  /**
   * Whether this Worker Commits its App. State from before components lacks
   * it, and there the anchor Committed.
   */
  commits?: boolean | undefined;
  /**
   * The App's Version after its last Commit, as this Worker last saw it.
   */
  version: string | undefined;
  /**
   * The public port of the App's Node on loopback, as this Worker last saw
   * it.
   */
  port: number | undefined;
  /**
   * The Worker's own Tailscale Service, if it has one on an Organism with
   * Tailscale.
   */
  service?: AppService | undefined;
  /**
   * The Worker's Artifact, as its App last Committed it.
   */
  artifact: string | undefined;
  /**
   * Whether the Worker has its own Service (`workersDev`).
   */
  workersDev: boolean | undefined;
  /**
   * For the Worker that Commits: a digest of the App's Brokered secrets last
   * stored with organismd, if any.
   */
  secrets: string | undefined;
  /**
   * For the Worker that Commits: whether revoking superseded App tokens
   * failed; the next deploy retries it.
   */
  revokePending: boolean;
  /**
   * For the Worker that Commits: every Artifact the App last Committed, in
   * Commit order, its router's last.
   */
  artifacts?: string[] | undefined;
  /**
   * For the Worker that Commits: the exposure the App last Committed, its
   * default script and each Worker's Service.
   */
  exposure?: string | undefined;
};

/**
 * One member of a component as its root Commits it: the attributes Alchemy
 * recorded for it, or, for the root, those it is reconciling.
 */
export type Member = {
  /**
   * The Worker's logical ID, as messages name it.
   */
  id: string;
  script: string;
  /**
   * Its staged Artifact, unknown while it waits on a Container's settings.
   */
  artifact: string | undefined;
  secrets: Record<string, string>;
  workersDev: boolean;
  crons: readonly string[];
  /**
   * What its `organism` attribute recorded, if it has one.
   */
  own: OwnApp | undefined;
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
 * Whether the Worker last Committed its App.
 */
const committed = (own: OwnApp | undefined) => own !== undefined && (own.commits ?? own.anchor);

/**
 * Whether a member of its own App needs a reconcile beside any change to its
 * Artifact: its exposure changed, or, for the Worker that Commits, it
 * didn't Commit last time or a token cleanup is pending. A change to any
 * other member reaches the committer through its bindings, which then wait
 * on that member's `workerName`.
 *
 * @param props - The Worker's props.
 * @param previous - Its `organism` attribute from its last deploy.
 * @param commits - Whether it Commits its App now.
 */
export const ownAppChanged = (
  props: Pick<Cloudflare.WorkerProps, "workersDev">,
  previous: OwnApp | undefined,
  commits: boolean,
) =>
  previous === undefined ||
  previous.workersDev !== workersDevOf(props) ||
  (commits && (!committed(previous) || previous.revokePending));

/**
 * What the App last Committed, as {@link commitWorkers} reads it, when the
 * Worker Committed it.
 */
const committedOf = (own: OwnApp | undefined): Committed | undefined =>
  own === undefined || !committed(own)
    ? undefined
    : {
        artifact: own.artifact,
        artifacts: own.artifacts ?? (own.artifact === undefined ? [] : [own.artifact]),
        version: own.version,
        secrets: own.secrets,
        revokePending: own.revokePending,
      };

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
 * The App's Brokered secrets (ADR 0005): every member's. organismd keeps one
 * set per App, so two members may share a name only with the same value.
 */
const secretsOf = Effect.fn(function* (members: readonly Member[]) {
  const secrets: Record<string, string> = {};
  const setBy: Record<string, string> = {};
  for (const member of members) {
    for (const [secret, value] of Object.entries(member.secrets)) {
      const other = setBy[secret];
      if (other !== undefined && secrets[secret] !== value) {
        return yield* new UnsupportedWorkerError({
          message: `Organism: Workers ${other} and ${member.id} give the secret ${secret} different values, but the Workers of one App share one set of Brokered secrets; give them one value or different names`,
        });
      }
      secrets[secret] = value;
      setBy[secret] = member.id;
    }
  }
  return secrets;
});

/**
 * A member's Brokered secrets from its `secrets` attribute.
 */
export const memberSecrets = (secrets: unknown): Record<string, string> =>
  Redacted.isRedacted(secrets) ? (Redacted.value(secrets) as Record<string, string>) : {};

/**
 * The Worker's own Service in the App's view, its `url` and its `urls`: the
 * Service's URL, then the Node's loopback URL.
 */
const exposureIn = (view: Client.AppView | undefined, script: string) => {
  const service = oneServiceOf(view?.workers?.find((own) => own.script === script)?.service);
  const loopback = view?.port === undefined ? undefined : `http://127.0.0.1:${view.port}`;
  const urls = [service?.url, loopback].filter((url) => url !== undefined);
  return { service, url: urls[0], urls };
};

/**
 * The name of the App the members of a component already belong to, if any
 * recorded one.
 */
export const recordedAppOf = (members: readonly Member[]) =>
  members.find((member) => member.own?.app !== undefined)?.own?.app;

/**
 * Reconciles a member that doesn't Commit its App: its App's root Commits
 * its Artifact after it. It records the App's name when one is known, and
 * reads its Service and URLs from the App as it stands.
 *
 * @param client - The organismd client.
 * @param worker - The member, with what the component's other members
 *   recorded.
 * @param previous - Its `organism` attribute from its last deploy.
 * @returns Its new `organism` attribute, `url` and `urls`.
 */
export const deployMember = Effect.fn("Organism.deployMember")(function* (
  client: Client.Client,
  worker: { script: string; artifact: string | undefined; workersDev: boolean },
  others: readonly Member[],
  previous: OwnApp | undefined,
) {
  const app = previous?.app ?? recordedAppOf(others);
  const view = app === undefined ? undefined : yield* client.getApp(app);
  const { service, url, urls } = exposureIn(view, worker.script);
  const own: OwnApp = {
    app,
    anchor: previous?.anchor ?? false,
    commits: false,
    version: view?.version ?? undefined,
    port: view?.port,
    service,
    artifact: worker.artifact,
    workersDev: worker.workersDev,
    secrets: undefined,
    revokePending: false,
  };
  return { organism: own, url, urls };
});

/**
 * Deploys a component as its own App from its root: creates the App under
 * the anchor's script name unless a member already records one, then Commits
 * every member under its own script with its own Service when `workersDev`
 * is on, the anchor's script as the default, behind a router when there is
 * more than one, and reads the root's Service and Node port back once every
 * Service settled.
 *
 * @param client - The organismd client.
 * @param root - The root's logical ID, FQN and instance ID, and the root as
 *   a member.
 * @param others - The component's other members, in Commit order.
 * @param previous - The root's `organism` attribute from its last deploy.
 * @returns The root's new `organism` attribute, its `url` and its `urls`.
 */
export const deployComponent = Effect.fn("Organism.deployComponent")(function* (
  client: Client.Client,
  root: { fqn: string; instanceId: string; member: Member },
  others: readonly Member[],
  previous: OwnApp | undefined,
) {
  const self = root.member;
  const members = [...others, self];
  const recorded = previous?.app ?? recordedAppOf(others);
  const app = recorded ?? self.script;
  const { created } =
    recorded === undefined
      ? yield* createOrAdopt(client, self.id, root.fqn, root.instanceId, app, DEFAULT_CONFIG)
      : { created: false };
  const anchor = recorded === undefined || previous?.anchor === true;
  const defaultScript = anchor
    ? self.script
    : (others.find((member) => member.own?.anchor === true)?.script ?? self.script);
  const workers = members.map((member) => ({
    artifact: member.artifact,
    script: member.script,
    service: member.workersDev ? {} : null,
    public: null,
  }));
  const exposure = JSON.stringify({
    defaultScript,
    services: members.map((member) => [member.script, member.workersDev]),
  });
  const previousExposure =
    previous?.exposure ??
    (committed(previous)
      ? JSON.stringify({
          defaultScript: self.script,
          services: [[self.script, previous?.workersDev]],
        })
      : undefined);
  // The router is staged each reconcile, which costs nothing when its
  // content-addressed Artifact is already there.
  const router =
    members.length === 1
      ? undefined
      : yield* client.stage(
          routerArtifact({
            primary: defaultScript,
            workerServices: Object.fromEntries(
              members
                .filter((member) => member.workersDev)
                .map((member) => [member.script, member.script]),
            ),
            crons: Object.fromEntries(
              members
                .filter((member) => member.crons.length > 0)
                .map((member) => [member.script, [...member.crons]]),
            ),
          }).artifact,
        );
  const result = yield* commitWorkers(
    client,
    app,
    {
      workers: [
        ...workers,
        ...(router === undefined ? [] : [{ artifact: router, router: true as const }]),
      ],
      secrets: yield* secretsOf(members),
      defaultScript,
      exposureChanged: previousExposure !== undefined && previousExposure !== exposure,
    },
    committedOf(previous),
    // A first Commit that fails leaves no App behind, so a retry can create
    // it again under the same name.
    created ? client.deleteApp(app).pipe(Effect.ignore) : Effect.void,
  );
  const view = yield* settledView(client, app, (view) =>
    members.flatMap((member) => exposureIn(view, member.script).service ?? []),
  );
  for (const member of members) {
    const notice = serviceNotice(member.id, exposureIn(view, member.script).service);
    if (notice !== undefined) {
      yield* Effect.logWarning(notice);
    }
  }
  const { service, url, urls } = exposureIn(view, self.script);
  // A member still waiting on a Container's settings Committed nothing.
  const pending = members.some((member) => member.artifact === undefined);
  const own: OwnApp = {
    app,
    anchor,
    commits: true,
    version: result.version,
    port: view?.port,
    service,
    artifact: result.artifact,
    workersDev: pending ? previous?.workersDev : self.workersDev,
    secrets: result.secrets,
    revokePending: result.revokePending,
    artifacts: result.artifacts,
    exposure: pending ? previous?.exposure : exposure,
  };
  return { organism: own, url, urls };
});
