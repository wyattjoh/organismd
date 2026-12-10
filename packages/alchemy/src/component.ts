// Workers as their own App: the Workers a stack joins through service
// bindings, a component (`componentOf` in `graph.ts`), are one App, as a
// Cloudflare Worker and the Workers it binds share one account. The App is
// named once, after its anchor's script name, and keeps that name, which
// every member records. Each member's provider stages its Artifact; a
// component's root, which reconciles after every Worker it binds, creates
// the App, owned by its anchor, and Commits every member at once, each under
// its own script with its own exposure, behind a router when there is more
// than one. With several roots, those a deploy reconciles meet and one
// Commits for all (`coordinator.ts`). A member removed from the stack is
// left out of the next Commit; the last member's delete deletes the App
// (`worker.ts`).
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
import { accessMarker, type Committed, commitWorkers } from "./commit.ts";
import { routerArtifact } from "./router.ts";
import { type AppService, oneServiceOf, serviceNotice, settledView } from "./service.ts";
import {
  type AppSettings,
  appSettingsOf,
  appSettingsRefusal,
  type OrganismWorkerOptions,
  settingsBody,
  settingsChanged,
} from "./settings.ts";
import { hostnamesOf, workersDevOf } from "./url.ts";

/**
 * The App's configuration was refused, such as a pinned name a live App
 * already has.
 */
export class AppConflictError extends Data.TaggedError("AppConflictError")<{
  readonly message: string;
}> {}

/**
 * The body of the `POST /apps` that creates the App `name` with its
 * members' App-wide `settings`. organismd refuses fields it doesn't know, so
 * unset settings are left out.
 */
export const createBody = (name: string, owner: string, settings: AppSettings) => ({
  name,
  owner,
  ...(settings.memoryMb === undefined ? {} : { memoryMb: settings.memoryMb }),
  ...(settings.placementWeight === undefined ? {} : { placementWeight: settings.placementWeight }),
  ...(Object.keys(settings.nodeEnv).length === 0 ? {} : { env: settings.nodeEnv }),
});

/**
 * The tag an App records as its owner: the Alchemy resource instance that
 * created it. A create whose response was lost finds its App again by it.
 */
export const ownerOf = Effect.fn(function* (fqn: string, instanceId: string) {
  const stack = yield* Stack;
  return `alchemy:${stack.name}/${stack.stage}/${fqn}/${instanceId}`;
});

/**
 * What a Worker deployed to an Organism as a member of its own App reports
 * of it, which {@link attributesOf} reads.
 */
export type OrganismAttributes = {
  /**
   * The App's name, which is also its Prefix: its anchor's script name when
   * the App was created. A member that reconciled before its App was named
   * on a first deploy records it on its next reconcile.
   */
  app: string | undefined;
  /**
   * Whether this Worker is its App's anchor: its script answers Hosts naming
   * no Worker. Once the anchor is removed, the root that Commits the App is.
   */
  anchor: boolean;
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
   * it, and there the anchor Committed.
   */
  commits?: boolean | undefined;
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
  /**
   * For the Worker that Commits: the FQNs of the Workers the App last
   * Committed, in Commit order, so a member that recorded no App name is
   * known to be in it.
   */
  members?: string[] | undefined;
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
   * Its staged Artifact, unknown while it waits on a Container's settings.
   */
  artifact: string | undefined;
  secrets: Record<string, string>;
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
 * Whether the Worker last Committed its App.
 */
const committed = (own: OwnApp | undefined) => own !== undefined && (own.commits ?? own.anchor);

/**
 * Whether a member of its own App needs a reconcile beside any change to its
 * Artifact: it recorded no App's name, its exposure changed, or, for the
 * Worker that Commits, it didn't Commit last time or a token cleanup is
 * pending. A change to any other member reaches each root through its
 * bindings, which then wait on that member's `workerName`.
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
  JSON.stringify(previous.options) !== JSON.stringify(props.organism) ||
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
 * The App's settings from every member's `organism` settings, refusing two
 * that disagree.
 */
const settingsOf = Effect.fn(function* (members: readonly Member[]) {
  const declaring = members.map((member) => ({ id: member.id, options: member.options }));
  const refusal = appSettingsRefusal(declaring);
  if (refusal !== undefined) {
    return yield* new UnsupportedWorkerError({ message: `Organism: ${refusal}` });
  }
  return appSettingsOf(declaring);
});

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
 * The Worker's own Service in the App's view; its public endpoint for
 * `hostnames`, with their URLs as the view reports them, else
 * `https://<hostname>`; its `url` and `urls`: every public URL, then the
 * Service's URL (`serviceUrl` when given, else the view's), then, for the
 * `anchor` alone, the Node's loopback URL, since a request there reaches
 * the App's default script; and its stock `domain`.
 */
const exposureIn = (
  view: Client.AppView | undefined,
  script: string,
  hostnames: readonly string[],
  { anchor, serviceUrl }: { anchor: boolean; serviceUrl?: string | undefined },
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
    !anchor || view?.port === undefined ? undefined : `http://127.0.0.1:${view.port}`;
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
 * own Service URL as the Organism's status gives it, then, for the anchor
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
  const anchor = previous?.anchor ?? false;
  const { service, endpoint, url, urls, domain } = exposureIn(
    view,
    worker.script,
    worker.hostnames,
    { anchor, serviceUrl: worker.serviceUrl },
  );
  const own: OwnApp = {
    app,
    anchor,
    commits: false,
    version: view?.version ?? undefined,
    port: view?.port,
    service: worker.workersDev ? service : undefined,
    public: endpoint,
    artifact: worker.artifact,
    workersDev: worker.workersDev,
    options: worker.options,
    secrets: undefined,
    revokePending: false,
  };
  return { organism: own, url, urls, domain };
});

/**
 * Whether this deploy takes over what someone else owns for the resource
 * `fqn`, as Alchemy's engine decides it: the resource's own `adopt(...)`,
 * else an enclosing `adopt(...)`, else the CLI's `--adopt`.
 */
const adopting = Effect.fn(function* (fqn: string) {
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
 * any one of them; a pending token cleanup any of them records is retried.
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
    revokePending: [first, ...rest].some((committed) => committed.revokePending),
  };
};

/**
 * Deploys a component as its own App from the roots Committing it now:
 * creates the App under the anchor's script name unless a member already
 * records one, with the App-wide settings its members' `organism` keys give
 * (or updates an existing App's to them), then Commits every member under
 * its own script with its own Service, tagged as its
 * `organism.tailscale.tags` say, when `workersDev` is on and its public
 * hostnames from `domain`, the anchor's script as the default, behind a
 * router when there is more than one, and reads each root's Service and
 * Node port back once every Service settled.
 *
 * @param client - The organismd client.
 * @param component - The component's anchor and roots, by FQN.
 * @param members - Every member, in Commit order: the roots Committing with
 *   what they staged now, the others as Alchemy recorded them.
 * @param committing - The roots Committing now.
 * @returns Each Committing root's new `organism` attribute, `url`, `urls`
 *   and `domain`, by FQN.
 */
export const deployComponent = Effect.fn("Organism.deployComponent")(function* (
  client: Client.Client,
  component: { anchor: string | undefined; roots: readonly string[] },
  members: readonly Member[],
  committing: readonly Root[],
) {
  const memberOf = (fqn: string | undefined) => members.find((member) => member.fqn === fqn);
  const rootOf = (fqn: string | undefined) => committing.find((root) => root.fqn === fqn);
  const recorded =
    committing.find((root) => root.previous?.app !== undefined)?.previous?.app ??
    recordedAppOf(members);
  // The anchor stays the anchor while it is a member; once it is removed,
  // the root whose logical ID sorts first takes its place, and the Hosts
  // naming no Worker with it.
  const anchor =
    members.find((member) => member.own?.anchor === true) ?? memberOf(component.anchor)!;
  const app = recorded ?? anchor.script;
  const stack = yield* Stack;
  const access = new Map(
    yield* Effect.forEach(members, (member) =>
      workerAccessWithin(stack, member.fqn).pipe(
        Effect.map((access) => [member.script, access] as const),
      ),
    ),
  );
  const gated = [...access.values()].some((entry) => entry !== undefined);
  // The anchor owns the App it names; it Commits on a first deploy.
  const owner = rootOf(anchor.fqn) ?? committing[0]!;
  const settings = yield* settingsOf(members);
  const created =
    recorded === undefined
      ? yield* createOwnApp(
          client,
          { id: memberOf(owner.fqn)!.id, fqn: owner.fqn, instanceId: owner.instanceId },
          app,
          settings,
        )
      : false;
  // Settings change in place, before the Commit, which organismd checks
  // against the Node's memory.
  const current = created ? undefined : yield* client.getApp(app);
  if (current !== undefined && settingsChanged(settings, current)) {
    yield* client.updateApp(app, settingsBody(settings));
  }
  const defaultScript = anchor.script;
  const workers = members.map((member) => {
    const policy = access.get(member.script);
    return {
      artifact: member.artifact,
      script: member.script,
      service: member.workersDev ? serviceOf(member) : null,
      public: member.hostnames.length === 0 ? null : { hostnames: member.hostnames },
      ...(policy === undefined ? {} : { access: accessMarker(policy) }),
    };
  });
  const exposure = JSON.stringify({
    defaultScript,
    services: members.map((member) => [
      member.script,
      member.workersDev,
      member.hostnames,
      // Left out without tags, as state from before them records it.
      ...(tagsOf(member) === undefined ? [] : [tagsOf(member)]),
    ]),
  });
  const roots = component.roots.map((fqn) => rootOf(fqn)?.previous ?? memberOf(fqn)?.own);
  const previousExposures = new Set(
    component.roots.flatMap((fqn, index) => exposureOf(roots[index], memberOf(fqn)!.script) ?? []),
  );
  // The router is staged each reconcile, which costs nothing when its
  // content-addressed Artifact is already there.
  const router =
    members.length === 1 && !gated
      ? undefined
      : yield* client.stage(
          routerArtifact({
            defaultScript,
            access: gated
              ? {
                  app,
                  policies: Object.fromEntries(
                    [...access].map(([script, entry]) => [script, entry?.policy ?? null]),
                  ),
                }
              : undefined,
            services: Object.fromEntries(
              members
                .filter((member) => member.workersDev)
                .map((member) => [member.script, member.script]),
            ),
            // Pingap forwards a public hostname's Host unchanged, so the
            // router, not its first label, picks the member it names.
            hostnames: Object.fromEntries(
              members.flatMap((member) =>
                member.hostnames.map((hostname) => [hostname, member.script]),
              ),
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
      exposureChanged:
        previousExposures.size > 1 ||
        (previousExposures.size === 1 && !previousExposures.has(exposure)),
    },
    committedOfRoots(roots),
    // A first Commit that fails leaves no App behind, so a retry can create
    // it again under the same name.
    created ? client.deleteApp(app).pipe(Effect.ignore) : Effect.void,
  );
  const view = yield* settledView(client, app, (view) =>
    members.flatMap(
      (member) => exposureIn(view, member.script, [], { anchor: false }).service ?? [],
    ),
  );
  for (const member of members) {
    const notice = serviceNotice(
      member.id,
      exposureIn(view, member.script, [], { anchor: false }).service,
    );
    if (notice !== undefined) {
      yield* Effect.logWarning(notice);
    }
  }
  // A member still waiting on a Container's settings Committed nothing.
  const pending = members.some((member) => member.artifact === undefined);
  return new Map(
    committing.map(({ fqn, previous }): [string, Deployed] => {
      const self = memberOf(fqn)!;
      const { service, endpoint, url, urls, domain } = exposureIn(
        view,
        self.script,
        pending ? (previous?.public?.hostnames ?? []) : self.hostnames,
        { anchor: self.script === defaultScript },
      );
      return [
        fqn,
        {
          organism: {
            app,
            anchor: fqn === anchor.fqn,
            commits: true,
            version: result.version,
            port: view?.port,
            service,
            public: endpoint,
            artifact: pending ? previous?.artifact : self.artifact,
            workersDev: pending ? previous?.workersDev : self.workersDev,
            options: self.options,
            secrets: result.secrets,
            revokePending: result.revokePending,
            artifacts: result.artifacts,
            exposure: pending ? previous?.exposure : exposure,
            members: members.map((member) => member.fqn),
          },
          url,
          urls,
          domain,
        },
      ];
    }),
  );
});
