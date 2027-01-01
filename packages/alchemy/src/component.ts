// Workers as their own App: the Workers a stack joins through service
// bindings, a component (`componentOf` in `graph.ts`), are one App, as a
// Cloudflare Worker and the Workers it binds share one account. The App is
// named once, after its primary Worker's script name, and keeps that name, which
// every member records. Each member's provider stages its Artifact; a
// component's root, which reconciles after every Worker it binds, creates
// the App, owned by its primary Worker, and Commits every member at once, each under
// its own script with its own exposure, behind a router when there is more
// than one. With several roots, those a deploy reconciles meet and one
// Commits for all (`coordinator.ts`). A member removed from the stack is
// left out of the next Commit; the last member's delete deletes the App
// (`worker.ts`).
import { createHash } from "node:crypto";
import { AdoptPolicy } from "alchemy/AdoptPolicy";
import { AlchemyContext } from "alchemy/AlchemyContext";
import type * as Cloudflare from "@alchemy.run/cloudflare";
import type * as Output from "alchemy/Output";
import { Stack } from "alchemy/Stack";
import * as Data from "effect/Data";
import * as Effect from "effect/Effect";
import * as Option from "effect/Option";
import * as Redacted from "effect/Redacted";
import { UnsupportedWorkerError, workerAccessWithin } from "./checks.ts";
import type * as Client from "./client.ts";
import { accessMarker, type Committed, commitWorkers, type WorkerArtifact } from "./commit.ts";
import { inKeyOrder, secretsDigest, sortedByKey } from "./env.ts";
import { type AccessStack, type Component, reachedWorkersOf } from "./graph.ts";
import { type AppService, oneServiceOf, serviceNotice, settledView } from "./service.ts";
import {
  type AppSettings,
  appSettingsOf,
  appSettingsRefusal,
  appTagsOf,
  keyOf,
  primaryTagsRefusal,
  type OrganismWorkerOptions,
  settingsChange,
} from "./settings.ts";
import { hostnamesOf, workersDevOf } from "./url.ts";

/**
 * The App's configuration was refused, such as a pinned name a live App
 * already has.
 */
export class AppConflictError extends Data.TaggedError("AppConflictError")<{
  readonly message: string;
}> {}

// Anything but true and unset counts, so that organismd refuses what isn't a
// boolean instead of it being dropped here.
const turnsRecordingOff = ({ recordRequests }: AppSettings) => (recordRequests ?? true) !== true;

/**
 * The body of the `POST /apps` that creates the App `name` with its
 * members' App-wide `settings`. organismd refuses fields it doesn't know, so
 * unset settings are left out.
 */
export const createBody = (name: string, owner: string, settings: AppSettings) => ({
  name,
  owner,
  ...(settings.memoryMb === undefined ? {} : { memoryMb: settings.memoryMb }),
  ...(Object.keys(settings.nodeEnv).length === 0 ? {} : { env: settings.nodeEnv }),
  ...(turnsRecordingOff(settings) ? { recordRequests: settings.recordRequests } : {}),
});

/**
 * The tag an App records as its owner: the Alchemy resource instance that
 * created it. A create whose response was lost finds its App again by it.
 */
export const ownerOf = Effect.fn(function* (fqn: string, instanceId: string) {
  return `${yield* stackOwner}${fqn}/${instanceId}`;
});

/**
 * What every owner tag of this stack and stage starts with.
 */
const stackOwner = Effect.gen(function* () {
  const stack = yield* Stack;
  return `alchemy:${stack.name}/${stack.stage}/`;
});

/**
 * What a Worker deployed to an Organism as a member of its own App reports
 * of it, which {@link attributesOf} reads.
 */
export type OrganismAttributes = {
  /**
   * The App's name, which is also its Prefix: its primary Worker's script name when
   * the App was created. A member that reconciled before its App was named
   * on a first deploy records it on its next reconcile.
   */
  app: string | undefined;
  /**
   * Whether this Worker is its App's primary Worker: its script answers Hosts naming
   * no Worker. Once the primary Worker is removed, the root that Commits the App is.
   */
  primary: boolean;
  /**
   * The App's Version after its last Commit, as this Worker last saw it:
   * a member that doesn't Commit its App reads it before the Commit.
   */
  version: string | undefined;
  /**
   * The public port of the App's Node on loopback, as this Worker last saw
   * it. A Roll can move it.
   */
  port: number | undefined;
  /**
   * The Worker's own Tailscale Service, if it has one on an Organism with
   * Tailscale.
   */
  service?: AppService | undefined;
  /**
   * The Worker's public hostnames (`domain`), and their URLs, absent when it
   * has none.
   */
  public?: { hostnames: string[]; urls: string[] } | undefined;
  /**
   * The Worker's Artifact, as its App last Committed it.
   */
  artifact: string | undefined;
};

/**
 * The `organism` attribute of a Worker that is a member of its own App: what
 * it reports, and what its next deploy compares.
 */
export type OwnApp = OrganismAttributes & {
  /**
   * Whether this Worker Commits its App. State from before components lacks
   * it, and there the primary Worker Committed.
   */
  commits?: boolean | undefined;
  /**
   * What State from before the rename calls `primary`; read it through
   * {@link isPrimary}. The Worker's next reconcile drops it.
   */
  anchor?: boolean | undefined;
  /**
   * Whether the Worker has its own Service (`workersDev`).
   */
  workersDev: boolean | undefined;
  /**
   * The Worker's `organism` settings as it last deployed them, absent when
   * it set none.
   */
  options?: OrganismWorkerOptions | undefined;
  /**
   * For the Worker that Commits: a digest of the App's native bindings last
   * stored with organismd, if any.
   */
  secrets: string | undefined;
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
  /**
   * For the Worker that Commits: the FQNs of the Workers the App last
   * Committed, in Commit order, so a member that recorded no App name is
   * known to be in it.
   */
  members?: string[] | undefined;
  /**
   * For the Worker that Commits: a digest of each Worker the App last
   * Committed ({@link memberDigests}), by FQN, against which its next plan
   * compares the members. State from before it was recorded lacks it, and
   * the next deploy then records it.
   */
  digests?: Record<string, string> | undefined;
  /**
   * The Durable Object classes the Worker no longer hosts, whose objects
   * stay in the App's Prefix; hosting one again serves them again.
   */
  retiredClasses?: string[] | undefined;
  /**
   * The class each of the Worker's Durable Object bindings held as it last
   * deployed, so a new `className` under one reads as the rename it is.
   */
  classBindings?: Record<string, string> | undefined;
};

/**
 * The Worker's `organism` attribute, which Alchemy's `Cloudflare.Worker` type
 * doesn't declare: what an Organism reports of the App the Worker is a
 * member of, such as `attributesOf(worker).app`.
 *
 * @param worker - A Worker or Website the stack declares.
 * @returns The attribute, as an Output.
 */
export const attributesOf = (worker: Cloudflare.Worker) =>
  (worker as unknown as { organism: Output.ObjectExpr<OrganismAttributes, never> }).organism;

/**
 * One member of a component as its root Commits it: the attributes Alchemy
 * recorded for it, or, for the root, those it is reconciling.
 */
export type Member = {
  /**
   * The Worker's logical ID, as messages name it.
   */
  id: string;
  fqn: string;
  script: string;
  /**
   * Its staged Artifact, unknown while it waits on an Artifact not yet staged.
   */
  artifact: string | undefined;
  secrets: Record<string, Client.NativeBinding>;
  workersDev: boolean;
  /**
   * Its public hostnames ({@link hostnamesOf}).
   */
  hostnames: string[];
  crons: readonly string[];
  /**
   * Its `organism` settings.
   */
  options: OrganismWorkerOptions | undefined;
  /**
   * What its `organism` attribute recorded, if it has one.
   */
  own: OwnApp | undefined;
};

const sameHostnames = (a: readonly string[], b: readonly string[]) =>
  a.length === b.length && a.every((hostname, index) => hostname === b[index]);

/**
 * Whether `own` records its App's primary Worker, in State from before the
 * rename too.
 */
const isPrimary = (own: OwnApp | undefined) => own?.primary ?? own?.anchor ?? false;

/**
 * Whether the Worker last Committed its App.
 */
const committed = (own: OwnApp | undefined) => own !== undefined && (own.commits ?? isPrimary(own));

/**
 * Whether a member of its own App needs a reconcile beside any change to its
 * Artifact: it recorded no App's name, its exposure changed, or, for the
 * Worker that Commits, it didn't Commit last time or a token cleanup is
 * pending. A change to any other member reaches each root through its
 * bindings, which then wait on that member's `workerName`, and
 * {@link membersChanged} finds one an earlier deploy left uncommitted.
 *
 * @param props - The Worker's props.
 * @param previous - Its `organism` attribute from its last deploy, named
 *   after the App the Worker Committing it recorded when it recorded none.
 * @param commits - Whether it Commits its App now.
 */
export const ownAppChanged = (
  props: Pick<Cloudflare.WorkerProps, "workersDev" | "domain" | "organism">,
  previous: OwnApp | undefined,
  commits: boolean,
) =>
  previous === undefined ||
  previous.app === undefined ||
  previous.workersDev !== workersDevOf(props) ||
  !sameHostnames(previous.public?.hostnames ?? [], hostnamesOf(props.domain)) ||
  keyOf(previous.options) !== keyOf(props.organism) ||
  (commits && !committed(previous));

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
      };

/**
 * The App's settings from every member's `organism` settings, refusing two
 * that disagree, and App tags other than those of its `primary` Worker.
 */
const settingsOf = Effect.fn(function* (members: readonly Member[], primary: Member) {
  const declaring = members.map((member) => ({ id: member.id, options: member.options }));
  const refusal = appSettingsRefusal(declaring) ?? primaryTagsRefusal(declaring, primary.id);
  if (refusal !== undefined) {
    return yield* new UnsupportedWorkerError({ message: `Organism: ${refusal}` });
  }
  return appSettingsOf(declaring);
});

/**
 * The settings only a newer organismd takes, each with the `GET /status`
 * field that says it does. Each is sent to one that doesn't only when set, so
 * only then is it refused.
 */
const NEWER_SETTINGS = [
  {
    setting: "organism.recordRequests: false",
    used: turnsRecordingOff,
    capability: "workerdRecordRequests",
  },
  {
    setting: "organism.protect: true",
    used: ({ protect }: AppSettings) => protect === true,
    capability: "workerdProtect",
  },
  {
    setting: "organism.storageWarnAtMb",
    used: ({ storageWarnAtMb }: AppSettings) => storageWarnAtMb !== undefined,
    capability: "workerdStorageWarning",
  },
] as const;

/**
 * Refuses a setting the organismd is too old to know.
 */
export const refuseNewerSettings = Effect.fn(function* (
  client: Client.Client,
  app: string,
  settings: AppSettings,
) {
  const used = NEWER_SETTINGS.filter((newer) => newer.used(settings));
  if (used.length === 0) {
    return;
  }
  const status = yield* client.status();
  const unknown = used.find(({ capability }) => status[capability] !== true);
  if (unknown !== undefined) {
    return yield* new UnsupportedWorkerError({
      message: `Organism: App ${app} sets \`${unknown.setting}\`, which this organismd is too old for; upgrade it, or remove the setting`,
    });
  }
});

/** Native bindings belong to each Worker's script, not a shared app-wide env. */
const secretsOf = (members: readonly Member[]): Client.CommitSecrets =>
  Object.fromEntries(
    [...members]
      .sort((a, b) => a.script.localeCompare(b.script))
      .filter((member) => Object.keys(member.secrets).length > 0)
      .map((member) => [member.script, member.secrets]),
  );

/**
 * Reads the Worker's sealed State attribute, including the old text-only shape.
 *
 * @param secrets - The recorded, Redacted set for the member.
 * @returns The native bindings or an empty set when not recorded.
 */
export const memberSecrets = (secrets: unknown): Record<string, Client.NativeBinding> =>
  Redacted.isRedacted(secrets)
    ? Object.fromEntries(
        Object.entries(
          Redacted.value(secrets) as Record<string, Client.NativeBinding | string>,
        ).map(([name, value]) => [
          name,
          typeof value === "string" ? { type: "secret_text", text: value } : value,
        ]),
      )
    : {};

/**
 * The Worker's own Service in the App's view; its public endpoint for
 * `hostnames`, with their URLs as the view reports them, else
 * `https://<hostname>`; its `url` and `urls`: every public URL, then the
 * Service's URL (`serviceUrl` when given, else the view's), then, for the
 * `primary` alone, the Node's loopback URL, since a request there reaches
 * the App's default script; and its stock `domain`.
 */
const exposureIn = (
  view: Client.AppView | undefined,
  script: string,
  hostnames: readonly string[],
  { primary, serviceUrl }: { primary: boolean; serviceUrl?: string | undefined },
) => {
  const own = view?.workers?.find((worker) => worker.script === script);
  const service = oneServiceOf(own?.service);
  const endpoint =
    hostnames.length === 0
      ? undefined
      : {
          hostnames: [...hostnames],
          urls: own?.public?.urls ?? hostnames.map((hostname) => `https://${hostname}`),
        };
  const loopback =
    !primary || view?.port === undefined ? undefined : `http://127.0.0.1:${view.port}`;
  const urls = [...(endpoint?.urls ?? []), serviceUrl ?? service?.url, loopback].filter(
    (url) => url !== undefined,
  );
  const [name, ...aliases] = hostnames;
  return {
    service,
    endpoint,
    url: urls[0],
    urls,
    domain: name === undefined ? undefined : { name, aliases, redirects: [] },
  };
};

/**
 * The tags a member gives its own Service, if any.
 */
const tagsOf = (member: Member) => member.options?.tailscale?.tags;

/**
 * A member's Service in its App's Commit: its own tags, else the daemon's
 * default `serviceTags`.
 */
const serviceOf = (member: Member) => {
  const tags = tagsOf(member);
  return tags === undefined ? {} : { tags };
};

/**
 * The members as their App's Commit lists them, each with its Access policy.
 */
const commitEntries = Effect.fn(function* (stack: AccessStack, members: readonly Member[]) {
  return yield* Effect.forEach(members, (member) =>
    workerAccessWithin(stack, member.fqn).pipe(
      Effect.map((policy): WorkerArtifact => ({
        artifact: member.artifact,
        script: member.script,
        service: member.workersDev ? serviceOf(member) : null,
        public: member.hostnames.length === 0 ? null : { hostnames: member.hostnames },
        ...(policy === undefined ? {} : { access: accessMarker(policy) }),
      })),
    ),
  );
});

/**
 * A digest of what a Commit holds for each member, by FQN: its Artifact,
 * exposure, Access policy, the tags and tailnet destinations it sets for the
 * App, and secrets, the last through {@link secretsDigest}, so it reveals
 * nothing about them.
 */
const memberDigests = Effect.fn(function* (
  client: Client.Client,
  members: readonly Member[],
  entries: readonly WorkerArtifact[],
) {
  const key = members.some((member) => Object.keys(member.secrets).length > 0)
    ? yield* client.digestKey()
    : undefined;
  return Object.fromEntries(
    members.map((member, index) => [
      member.fqn,
      createHash("sha256")
        .update(
          JSON.stringify([
            entries[index],
            secretsDigest(inKeyOrder(member.secrets), key),
            // Left out when unset, as State from before them was digested.
            ...(appTagsOf([member]) ?? []),
            ...(member.options?.outbound ?? []).map(sortedByKey),
          ]),
        )
        .digest("hex"),
    ]),
  );
});

/**
 * Whether the App serves a Worker that is none of its members now.
 */
const servesOthers = (view: Client.AppView | undefined, members: readonly Member[]) =>
  (view?.workers ?? []).some(({ script }) => members.every((member) => member.script !== script));

/**
 * Whether a Worker `root` reaches differs between two sets of members'
 * digests: `digests` now and `last`, which the root last Committed.
 */
const reachesChanged = (
  stack: AccessStack,
  root: string,
  digests: Record<string, string>,
  last: Record<string, string> | undefined,
) => reachedWorkersOf(stack, root).some((fqn) => digests[fqn] !== last?.[fqn]);

/**
 * Whether a root whose own Worker is unchanged must Commit its App all the
 * same: the App's last Commit holds a Worker since removed, or a Worker the
 * root reaches differs from what the root last Committed, such as one whose
 * new Artifact a deploy recorded before it stopped short of the root. A
 * member the root doesn't reach is another root's to Commit.
 *
 * @param client - The organismd client.
 * @param stack - The stack's declared resources.
 * @param root - The root's FQN.
 * @param component - Its component.
 * @param members - The component's members as Alchemy recorded them, without
 *   those whose last deploy didn't finish.
 * @param own - The root's `organism` attribute from its last deploy.
 * @param view - Its App as it stands.
 */
export const membersChanged = Effect.fn(function* (
  client: Client.Client,
  stack: AccessStack,
  root: string,
  component: Component,
  members: readonly Member[],
  own: OwnApp | undefined,
  view: Client.AppView | undefined,
) {
  const reached = reachedWorkersOf(stack, root).flatMap(
    (fqn) => members.find((member) => member.fqn === fqn) ?? [],
  );
  if (
    reached.length < reachedWorkersOf(stack, root).length ||
    own?.members?.some((fqn) => !component.workers.includes(fqn)) ||
    (members.length === component.workers.length && servesOthers(view, members))
  ) {
    return true;
  }
  const digests = yield* memberDigests(client, reached, yield* commitEntries(stack, reached));
  return reachesChanged(stack, root, digests, own?.digests);
});

/**
 * The name of the App the members of a component already belong to, if any
 * recorded one.
 */
export const recordedAppOf = (members: readonly Member[]) =>
  members.find((member) => member.own?.app !== undefined)?.own?.app;

/**
 * Reconciles a member that doesn't Commit its App: its App's root Commits
 * its Artifact after it. It records the App's name when one is known, and
 * reads its Service from the App as it stands, which a first deploy hasn't
 * created yet. Its URLs come from its props: its public hostnames, then its
 * own Service URL as the Organism's status gives it, then, for the primary Worker
 * alone, the Node's loopback URL.
 *
 * @param client - The organismd client.
 * @param worker - The member, with its Service URL ({@link serviceUrlOf}).
 * @param others - The component's other members, as Alchemy recorded them.
 * @param previous - Its `organism` attribute from its last deploy.
 * @returns Its new `organism` attribute, `url`, `urls` and `domain`.
 */
export const deployMember = Effect.fn("Organism.deployMember")(function* (
  client: Client.Client,
  worker: {
    script: string;
    artifact: string | undefined;
    workersDev: boolean;
    hostnames: string[];
    options: OrganismWorkerOptions | undefined;
    serviceUrl: string | undefined;
  },
  others: readonly Member[],
  previous: OwnApp | undefined,
) {
  const app = previous?.app ?? recordedAppOf(others);
  const view = app === undefined ? undefined : yield* client.getApp(app);
  const primary = isPrimary(previous);
  const { service, endpoint, url, urls, domain } = exposureIn(
    view,
    worker.script,
    worker.hostnames,
    { primary, serviceUrl: worker.serviceUrl },
  );
  const own: OwnApp = {
    app,
    primary,
    commits: false,
    version: view?.version ?? undefined,
    port: view?.port,
    service: worker.workersDev ? service : undefined,
    public: endpoint,
    artifact: worker.artifact,
    workersDev: worker.workersDev,
    options: worker.options,
    secrets: undefined,
  };
  return { organism: own, url, urls, domain };
});

/**
 * Whether this deploy takes over what someone else owns for the resource
 * `fqn`, as Alchemy's engine decides it: the resource's own `adopt(...)`,
 * else an enclosing `adopt(...)`, else the CLI's `--adopt`.
 */
export const adopting = Effect.fn(function* (fqn: string) {
  const own = ((yield* Stack).resources[fqn] as { Adopt?: boolean } | undefined)?.Adopt;
  if (own !== undefined) {
    return own;
  }
  const policy = yield* Effect.serviceOption(AdoptPolicy);
  if (Option.isSome(policy)) {
    return policy.value;
  }
  const context = yield* Effect.serviceOption(AlchemyContext);
  return Option.isSome(context) && context.value.adopt;
});

/**
 * Why the Worker `id` can't deploy as the App `app`, which `owner` holds.
 */
const takeoverRefusal = (id: string, app: string, owner: string | undefined) =>
  `Organism: Worker ${id} deploys as App ${app}, which ${owner === undefined ? "another" : owner} owns; re-run with \`alchemy deploy --adopt\` to take it over, as when moving an App created before Workers deployed as their own App, or pick another \`name\``;

/**
 * Refuses, unless this deploy adopts, to deploy the Worker as App `app`
 * when someone else owns an App of that name, so a plan fails before
 * anything changes.
 */
export const refuseForeignApp = Effect.fn(function* (
  client: Client.Client,
  worker: { id: string; fqn: string; instanceId: string },
  app: string,
) {
  const view = yield* client.getApp(app);
  if (
    view === undefined ||
    view.owner === (yield* ownerOf(worker.fqn, worker.instanceId)) ||
    (yield* adopting(worker.fqn))
  ) {
    return;
  }
  return yield* new AppConflictError({ message: takeoverRefusal(worker.id, app, view.owner) });
});

/**
 * Creates the App `app` for the component's root Worker, owned by it. An App of that name
 * it already owns, which an earlier attempt may have created and lost the
 * response of, is its own; one someone else owns it takes over when this
 * deploy adopts (`alchemy deploy --adopt`). Answers whether it created the
 * App.
 */
const createOwnApp = Effect.fn(function* (
  client: Client.Client,
  worker: { id: string; fqn: string; instanceId: string },
  app: string,
  settings: AppSettings,
) {
  const owner = yield* ownerOf(worker.fqn, worker.instanceId);
  return yield* client.createApp(createBody(app, owner, settings)).pipe(
    Effect.as(true),
    Effect.catchIf(
      (error) => error.status === 409,
      (error) =>
        Effect.gen(function* () {
          const view = yield* client.getApp(app);
          if (view?.owner === owner) {
            yield* recordedApp(client, worker, app);
            return false;
          }
          if (view === undefined) {
            return yield* new AppConflictError({
              message: `Organism: Worker ${worker.id} can't use the name ${app}: ${error.message}. Pick another \`name\`, or leave it unset so each stage gets its own App.`,
            });
          }
          if (!(yield* adopting(worker.fqn))) {
            return yield* new AppConflictError({
              message: takeoverRefusal(worker.id, app, view.owner),
            });
          }
          yield* client.updateApp(app, { owner, adopt: true });
          return false;
        }),
    ),
  );
});

/**
 * The App `app` when the Worker owns it, else `undefined`: a create whose
 * response was lost leaves the Worker no attributes naming it, so a destroy
 * finds it by the name it would have had.
 */
export const ownedApp = Effect.fn(function* (
  client: Client.Client,
  worker: { fqn: string; instanceId: string },
  app: string,
) {
  const view = yield* client.getApp(app);
  return view !== undefined && view.owner === (yield* ownerOf(worker.fqn, worker.instanceId))
    ? app
    : undefined;
});

/**
 * Whether a resource of this stack and stage owns the App: any of them, since
 * the App keeps the owner its first primary Worker gave it once that one is removed.
 */
export const ownedByStack = Effect.fn(function* (view: Client.AppView) {
  return view.owner?.startsWith(yield* stackOwner) ?? false;
});

/**
 * Whether the App `view`, which the state records for the Worker, still has
 * to be bound to this stack: one of its own that no stack manages, as from
 * before leased creates, which only a deploy that adopts may change. A deploy
 * without a Stack lease has nothing to bind it with, and organismd takes its
 * changes to such an App as they are, so it never has to. The state may name any App, so one that someone else owns is refused, whether
 * or not this deploy adopts: `--adopt` takes over an App by the name a Worker
 * declares, never by what the state alone says.
 */
export const needsBinding = Effect.fn(function* (
  client: Client.Client,
  worker: { id: string; fqn: string },
  view: Client.AppView,
) {
  if (!(yield* ownedByStack(view))) {
    return yield* new AppConflictError({
      message: `Organism: the state records Worker ${worker.id} in App ${view.name}, which ${view.owner ?? "another"} owns, not this stack, so it is left as it is. Correct the Worker's row in the state, or remove the Worker, which leaves that App alone`,
    });
  }
  return client.leased() && (view.managedBy ?? undefined) === undefined;
});

/**
 * Refuses to change the App `view`, one of this stack's own that no stack
 * manages, unless this deploy adopts.
 */
export const refuseUnbound = Effect.fn(function* (
  worker: { id: string; fqn: string },
  view: Client.AppView,
) {
  if (yield* adopting(worker.fqn)) {
    return;
  }
  return yield* new AppConflictError({
    message: `Organism: Worker ${worker.id} deploys as App ${view.name}, which no stack manages; re-run with \`alchemy deploy --adopt\` to bind it to this stack`,
  });
});

/**
 * The App `app` the Worker already deploys as, as it stands, once this
 * stack may change it: bound to it when this deploy adopts one of its own
 * that no stack manages. `undefined` when there is no such App.
 */
const recordedApp = Effect.fn(function* (
  client: Client.Client,
  worker: { id: string; fqn: string },
  app: string,
) {
  const view = yield* client.getApp(app);
  if (view === undefined || !(yield* needsBinding(client, worker, view))) {
    return view;
  }
  yield* refuseUnbound(worker, view);
  return yield* client.updateApp(app, { owner: view.owner, adopt: true });
});

/**
 * A root of a component Committing its App: its FQN and instance ID, and
 * its `organism` attribute from its last deploy.
 */
export type Root = { fqn: string; instanceId: string; previous: OwnApp | undefined };

/**
 * A root's attributes after its App's Commit.
 */
export type Deployed = {
  organism: OwnApp;
  url: string | undefined;
  urls: string[];
  domain: { name: string; aliases: string[]; redirects: never[] } | undefined;
};

/**
 * The exposure `own` last Committed, the default script and each Worker's
 * Service and hostnames; state from before components records none, and
 * then its Worker `script` alone was Committed.
 */
const exposureOf = (own: OwnApp | undefined, script: string) =>
  own?.exposure ??
  (committed(own)
    ? JSON.stringify({
        defaultScript: script,
        services: [[script, own?.workersDev, own?.public?.hostnames ?? []]],
      })
    : undefined);

/**
 * What the App last Committed, from what its roots recorded. A root its
 * last Commits left out records an older Commit, so when the roots disagree
 * the App is Committed and its secrets stored again rather than trusting
 * any one of them.
 */
const committedOfRoots = (roots: readonly (OwnApp | undefined)[]): Committed | undefined => {
  const [first, ...rest] = roots.flatMap((own) => committedOf(own) ?? []);
  if (first === undefined) {
    return undefined;
  }
  const same = (key: (committed: Committed) => unknown) =>
    rest.every((other) => JSON.stringify(key(other)) === JSON.stringify(key(first)));
  return {
    ...first,
    artifacts: same((committed) => committed.artifacts) ? first.artifacts : [],
    secrets: same((committed) => committed.secrets) ? first.secrets : "unknown",
  };
};

/**
 * Deploys a component as its own App from the roots Committing it now:
 * creates the App under the primary Worker's script name unless a member already
 * records one, with the App-wide settings its members' `organism` keys give
 * and Commits every member under
 * its own script with its own Service, tagged as its
 * `organism.tailscale.tags` say, when `workersDev` is on and its public
 * hostnames from `domain`, the primary Worker's script as the default, behind a
 * router when there is more than one, and reads each root's Service and
 * Node port back once every Service settled.
 *
 * @param client - The organismd client.
 * @param component - The component's primary Worker and roots, by FQN.
 * @param members - Every member, in Commit order: the roots Committing with
 *   what they staged now, the others as Alchemy recorded them.
 * @param committing - The roots Committing now.
 * @param commitSource - Names the git commit the Workers were built from.
 * @returns Each Committing root's new `organism` attribute, `url`, `urls`
 *   and `domain`, by FQN.
 */
export const deployComponent = Effect.fn("Organism.deployComponent")(function* (
  client: Client.Client,
  component: { primary: string | undefined; roots: readonly string[] },
  members: readonly Member[],
  committing: readonly Root[],
  commitSource: () => Promise<Client.CommitSource | undefined>,
) {
  const memberOf = (fqn: string | undefined) => members.find((member) => member.fqn === fqn);
  const rootOf = (fqn: string | undefined) => committing.find((root) => root.fqn === fqn);
  const recorded =
    committing.find((root) => root.previous?.app !== undefined)?.previous?.app ??
    recordedAppOf(members);
  // The primary Worker stays the primary Worker while it is a member; once it is removed,
  // the root whose logical ID sorts first takes its place, and the Hosts
  // naming no Worker with it.
  const primary = members.find((member) => isPrimary(member.own)) ?? memberOf(component.primary)!;
  const app = recorded ?? primary.script;
  const stack = yield* Stack;
  // The primary Worker owns the App it names; it Commits on a first deploy.
  const owner = rootOf(primary.fqn) ?? committing[0]!;
  const settings = yield* settingsOf(members, primary);
  yield* refuseNewerSettings(client, app, settings);
  const appTags = appTagsOf(members);
  const committer = {
    id: memberOf(owner.fqn)!.id,
    fqn: owner.fqn,
    instanceId: owner.instanceId,
  };
  const created =
    recorded === undefined ? yield* createOwnApp(client, committer, app, settings) : false;
  const current = created
    ? undefined
    : recorded === undefined
      ? yield* client.getApp(app)
      : yield* recordedApp(client, committer, app);
  const defaultScript = primary.script;
  const workers = yield* commitEntries(stack, members);
  const digests = yield* memberDigests(client, members, workers);
  const policies = workers.flatMap(({ script, access }) =>
    access === undefined ? [] : [[script, access.digest]],
  );
  const outbound = settings.outbound?.length === 0 ? undefined : settings.outbound;
  const exposure = JSON.stringify({
    defaultScript,
    services: members.map((member) => [
      member.script,
      member.workersDev,
      member.hostnames,
      // Left out without tags, as state from before them records it.
      ...(tagsOf(member) === undefined ? [] : [tagsOf(member)]),
    ]),
    ...(appTags === undefined ? {} : { appTags }),
    // A policy-only change does not stage a new Artifact.
    ...(policies.length === 0 ? {} : { policies }),
    ...(outbound === undefined ? {} : { outbound: outbound.map(sortedByKey) }),
  });
  const roots = component.roots.map((fqn) => rootOf(fqn)?.previous ?? memberOf(fqn)?.own);
  const previousExposures = new Set(
    component.roots.flatMap((fqn, index) => exposureOf(roots[index], memberOf(fqn)!.script) ?? []),
  );
  // A root that took no part in the last Commits records an older one, which
  // may match the members again though the App serves something else.
  const outdated =
    servesOthers(current, members) ||
    component.roots.some((root, index) => {
      const last = roots[index]?.digests;
      return last !== undefined && reachesChanged(stack, root, digests, last);
    });
  const result = yield* commitWorkers(
    client,
    app,
    {
      workers,
      secrets: secretsOf(members),
      defaultScript,
      appTags,
      outbound,
      settings: current === undefined ? undefined : settingsChange(settings, current),
      exposureChanged:
        outdated ||
        previousExposures.size > 1 ||
        (previousExposures.size === 1 && !previousExposures.has(exposure)),
    },
    committedOfRoots(roots),
    // A first Commit that fails leaves no App behind, so a retry can create
    // it again under the same name.
    created ? client.deleteApp(app).pipe(Effect.ignore) : Effect.void,
    commitSource,
  );
  // A member still waiting on an Artifact not yet staged Committed nothing.
  const pending = members.some((member) => member.artifact === undefined);
  // Only once a Commit succeeded, so a failed first one can still delete the
  // App it created.
  const protect = settings.protect ?? false;
  // Neither is part of a Commit, so neither ever Rolls the App.
  const change = {
    ...(protect === (current?.protect ?? false) ? {} : { protect }),
    ...(settings.storageWarnAtMb === current?.storageWarnAtMb
      ? {}
      : { storageWarnAtMb: settings.storageWarnAtMb ?? null }),
  };
  if (!pending && Object.keys(change).length > 0) {
    yield* client.updateApp(app, change);
  }
  const view = yield* settledView(client, app, (view) =>
    members.flatMap(
      (member) => exposureIn(view, member.script, [], { primary: false }).service ?? [],
    ),
  );
  for (const member of members) {
    const notice = serviceNotice(
      member.id,
      exposureIn(view, member.script, [], { primary: false }).service,
    );
    if (notice !== undefined) {
      yield* Effect.logWarning(notice);
    }
  }
  return new Map(
    committing.map(({ fqn, previous }): [string, Deployed] => {
      const self = memberOf(fqn)!;
      const { service, endpoint, url, urls, domain } = exposureIn(
        view,
        self.script,
        pending ? (previous?.public?.hostnames ?? []) : self.hostnames,
        { primary: self.script === defaultScript },
      );
      return [
        fqn,
        {
          organism: {
            app,
            primary: fqn === primary.fqn,
            commits: true,
            version: result.version,
            port: view?.port,
            service,
            public: endpoint,
            artifact: pending ? previous?.artifact : self.artifact,
            workersDev: pending ? previous?.workersDev : self.workersDev,
            options: self.options,
            secrets: result.secrets,
            artifacts: result.artifacts,
            exposure: pending ? previous?.exposure : exposure,
            members: members.map((member) => member.fqn),
            digests: pending ? previous?.digests : digests,
          },
          url,
          urls,
          domain,
        },
      ];
    }),
  );
});
