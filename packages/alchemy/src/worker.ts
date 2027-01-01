// The Organism provider for Alchemy's stock `Cloudflare.Worker` type (ADR
// 0003): it builds the Worker into one module (ADR 0004) and stages it as an
// Artifact. Its App Commits it: the App its component of Workers joined by
// service bindings is, which the component's roots
// create and Commit, meeting when there are several (`coordinator.ts`), and
// its last member deletes (`component.ts`). The Artifact also
// carries the Worker's Queue Consumers, which organismd attaches when the Worker
// is deployed, and the manifest of its static assets, whose bodies are
// staged first.
import { createHash } from "node:crypto";
import * as Cloudflare from "@alchemy.run/cloudflare";
import { isResolved } from "alchemy/Diff";
import * as Output from "alchemy/Output";
import * as Provider from "alchemy/Provider";
import { Stack } from "alchemy/Stack";
import { isResourceState, State } from "alchemy/State";
import * as Duration from "effect/Duration";
import * as Effect from "effect/Effect";
import * as Exit from "effect/Exit";
import * as Option from "effect/Option";
import * as Redacted from "effect/Redacted";
import { readSiteAssets, type SiteAssets, stageAssets } from "./assets.ts";
import {
  type BindingRow,
  bindingConfig,
  consumerEntry,
  hostedBindings,
  hostedClasses,
  itemsOf,
  refusalOf,
  retiredClasses,
} from "./bindings.ts";
import { planWarning } from "./warnings.ts";
import { workflowAliasRefusal } from "./workflows.ts";
import {
  assetOnlyDeploy,
  type BuildInput,
  type Built,
  buildWorker,
  compatibility,
  isWebsite,
  plannedBuild,
  sourceInputHash,
  withAssets,
  withConfig,
  withD1Migrations,
  withSource,
} from "./build.ts";
import {
  consumersOf,
  pinnedNameRefusal,
  refuseUnsupported,
  resolveKnown,
  UnsupportedWorkerError,
  VITE_SOURCE_PROVIDERS,
  workerAccessWithin,
  workerPropsRefusal,
} from "./checks.ts";
import * as Client from "./client.ts";
import { makeCoordinator } from "./coordinator.ts";
import { envConfig, envRefusal, nativeBindings, withSecrets, workerEnv } from "./env.ts";
import {
  adopting,
  type Deployed,
  deployComponent,
  deployMember,
  type Member,
  memberSecrets,
  membersChanged,
  needsBinding,
  type OwnApp,
  ownAppChanged,
  ownedApp,
  ownedByStack,
  refuseForeignApp,
  refuseUnbound,
  type Root,
  AppConflictError,
} from "./component.ts";
import { workerMigrations } from "./d1.ts";
import { movedFrom, moveSteps, planClassMoves } from "./do-moves.ts";
import {
  awaitNamedCallees,
  componentOf,
  declaredItemsOf,
  readRecordedWorkers,
  recordedAppsOf,
  recordedWorkersOf,
  WORKER_STABLES,
} from "./graph.ts";
import { sourceSince } from "./git.ts";
import { legacyPrimaryAlias } from "./legacy.ts";
import { defaultScriptName } from "./name.ts";
import { outboundRefusal } from "./outbound.ts";
import { appTagsRefusal, tagsRefusal } from "./settings.ts";
import {
  hostnamesOf,
  hostnamesRefusal,
  selfUrlNames,
  selfUrlOf,
  selfUrlRefusal,
  serviceUrlOf,
  withoutEnvEffects,
  workersDevOf,
} from "./url.ts";

/**
 * The Worker's attributes, with the Brokered secrets its App stores with
 * organismd (ADR 0005) and, for a member of its own App, that App.
 */
type WorkerAttributes = Cloudflare.Worker["Attributes"] & {
  secrets?: Redacted.Redacted<Record<string, Client.NativeBinding>> | undefined;
  organism?: OwnApp | undefined;
};

/**
 * The Worker props the provider reads, with the flag Alchemy sets on a Worker
 * declared without an Effect implementation.
 */
type Props = Cloudflare.WorkerProps & {
  isExternal?: boolean;
};

/**
 * Fails with `refusal`, naming the Worker, unless it is `undefined`.
 */
const refuseIf = (fqn: string, refusal: string | undefined) =>
  refusal === undefined ? Effect.void : refuse(fqn, refusal);

/**
 * Refuses props, binding data or env values an Organism can't deploy, so the
 * plan fails before anything is written, naming the prop, binding, class or
 * value, then warns about the Durable Object classes it retires or hosts
 * again. Class moves are checked separately against the App's Commit.
 */
const validate = (
  fqn: string,
  props: Props,
  rows: readonly BindingRow[],
  script: string | undefined,
  output: WorkerAttributes | undefined,
  departures: readonly string[],
  requireResolvedServiceProps = false,
) =>
  refuseIf(
    fqn,
    workerPropsRefusal(props) ??
      refusalOf(rows, {
        script,
        previousClasses: classesOf(output),
        requireResolvedServiceProps,
      }) ??
      envRefusal(workerEnv(props.env, rows, undefined)),
  ).pipe(Effect.andThen(warnRetirements(fqn, rows, script, output, departures)));

/**
 * Warns, at plan time, about each Durable Object class the Worker stops
 * hosting, whose objects stay in the App's Prefix, and each retired class it
 * hosts again, which serves them again.
 */
const warnRetirements = (
  fqn: string,
  rows: readonly BindingRow[],
  script: string | undefined,
  output: WorkerAttributes | undefined,
  departures: readonly string[],
) =>
  Effect.gen(function* () {
    const current = hostedClasses(rows, script);
    for (const className of retiredClasses(classesOf(output), [], [...current, ...departures])) {
      yield* planWarning(
        `Worker ${fqn} retires Durable Object class ${className}; its objects stay in the App's Prefix, and hosting the class again under this Worker serves them again`,
      );
    }
    for (const className of output?.organism?.retiredClasses ?? []) {
      if (current.includes(className)) {
        yield* planWarning(
          `Worker ${fqn} hosts retired Durable Object class ${className} again, serving the objects the App's Prefix kept`,
        );
      }
    }
  });

/**
 * The `organism` attribute `attributes` records, with the Durable Object
 * classes the Worker has retired and the class each binding holds.
 */
const withClasses = (
  attributes: WorkerAttributes,
  rows: readonly BindingRow[],
  script: string,
  output: WorkerAttributes | undefined,
  departures: readonly string[],
): WorkerAttributes => {
  if (attributes.organism === undefined) {
    return attributes;
  }
  const retired = retiredClasses(classesOf(output), output?.organism?.retiredClasses ?? [], [
    ...hostedClasses(rows, script),
    ...departures,
  ]);
  const bindings = hostedBindings(rows, script);
  return {
    ...attributes,
    organism: {
      ...attributes.organism,
      retiredClasses: retired.length === 0 ? undefined : retired,
      classBindings: Object.keys(bindings).length === 0 ? undefined : bindings,
    },
  };
};

const refuse = (fqn: string, message: string) =>
  Effect.fail(new UnsupportedWorkerError({ message: `Organism: Worker ${fqn}: ${message}` }));

/**
 * The Durable Object classes a deployed Worker hosts.
 */
const classesOf = (output: WorkerAttributes | undefined) =>
  Object.keys(output?.durableObjectNamespaces ?? {});

/**
 * The App a deployed Worker is a member of, if it is its own App's.
 */
const ownAppOf = (output: WorkerAttributes | undefined) => output?.organism;

/**
 * The `organism` attribute `own`, naming its App `app` when it recorded
 * none: a member deployed before its App was named.
 */
const namedApp = (own: OwnApp | undefined, app: string | undefined): OwnApp | undefined =>
  own === undefined ? undefined : { ...own, app: own.app ?? app };

/**
 * The Worker's crons: its own plus those its bindings contribute.
 */
const cronsOf = (props: Props, bindings: readonly BindingRow[]) => [
  ...new Set([
    ...(props.crons ?? []),
    ...bindings.flatMap((row) => (row.data?.crons as string[] | undefined) ?? []),
  ]),
];

/**
 * The env a Website's build sees, each `Worker.URL` already its URL: a Vite
 * Website's, or a Foldkit or Effect UI app's (built by Vite through its own
 * source provider), sees `VITE_`-prefixed plain vars, which Vite can inline
 * into the client bundle. Other source providers see the plain vars too.
 * Redacted values must never enter a build, even with a public prefix.
 */
const websiteEnvOf = (props: Props, env: ReturnType<typeof workerEnv>) => {
  const viteEnv =
    props.vite !== undefined || VITE_SOURCE_PROVIDERS.includes(props.source?.provider as string);
  return Object.fromEntries(
    Object.entries(env.plain).filter(([name]) => !viteEnv || name.startsWith("VITE_")),
  );
};

/**
 * Whether the Worker's `assets` config runs its code ahead of its assets.
 */
const runWorkerFirstOf = (props: Props) => {
  const runWorkerFirst = typeof props.assets === "object" ? props.assets.runWorkerFirst : undefined;
  return runWorkerFirst !== undefined && runWorkerFirst !== false;
};

// A plan builds each Worker to validate it and an apply builds it again; both
// run in one process, so the second reuses the first's output.
const builds = new Map<string, Built>();

/**
 * Builds the Worker under the script name `script`, which tags its console
 * output, its `Worker.URL` bindings holding `selfUrl`. A
 * Website's digest covers its source's input digest in place of its module
 * and assets, so with `planned` it isn't built at all: a plan compares that
 * digest first and builds only a Website that changed.
 */
const build = Effect.fn(function* (
  fqn: string,
  props: Props,
  bindings: readonly BindingRow[],
  script: string,
  selfUrl: string | undefined,
  planned = false,
) {
  const stack = yield* Stack;
  const website = isWebsite(props);
  const external = props.isExternal === true || website;
  const crons = cronsOf(props, bindings);
  const env = workerEnv(props.env, bindings, selfUrl);
  const input: BuildInput = {
    fqn,
    script,
    main: props.main ?? undefined,
    vite: props.vite,
    source: props.source,
    env: website ? websiteEnvOf(props, env) : undefined,
    external,
    compatibility: compatibility(props.compatibility, external),
    crons,
    runWorkerFirst: runWorkerFirstOf(props),
    stack: { name: stack.name, stage: stack.stage },
    output: props.build?.output,
    exports: external ? undefined : props.exports,
    build: props.build,
  };
  // The exports hold live constructors and services, and the build options
  // may hold plugins, so the key keeps only each export's kind and SQL
  // migration snapshot, and the build options without their plugins.
  const key = JSON.stringify({
    ...input,
    exports: Object.entries(input.exports ?? {}).map(([name, value]) => [
      name,
      value.kind,
      value.kind === "sqlMigrations" ? value.snapshot : undefined,
    ]),
    build: { ...input.build, input: { ...input.build?.input, plugins: undefined } },
  });
  // A Website's module and assets follow from its source's input and
  // these settings, its `assets` config among them. The input is hashed
  // after a build, which may write into the project (TanStack Start's route
  // tree), so the next plan finds it as the build left it.
  const sourceDigest = Effect.fn(function* () {
    const inputHash = yield* sourceInputHash(input);
    return inputHash === undefined
      ? undefined
      : createHash("sha256")
          .update(JSON.stringify([inputHash, key, props.assets]))
          .digest("hex");
  });
  if (planned && website) {
    const source = yield* sourceDigest();
    return source === undefined ? plannedBuild(input) : withSource(plannedBuild(input), source);
  }
  const cached = builds.get(key);
  if (cached !== undefined) {
    return cached;
  }
  const built = yield* buildWorker(input);
  const source = yield* sourceDigest();
  const result = source === undefined ? built : withSource(built, source);
  builds.set(key, result);
  return result;
});

/**
 * The Worker's static assets: the client assets its source built, read with
 * its `assets` config, for a Website, else its `assets` prop. A Website
 * planned without building has none yet.
 *
 * @param props - The Worker's source and explicit asset settings.
 * @param built - The built asset directory and its derived settings.
 * @returns The assets to stage, if any.
 */
export const siteOf = (
  props: Pick<Props, "assets" | "source" | "vite">,
  built: Pick<Built, "assets" | "assetsConfig">,
) =>
  isWebsite(props)
    ? built.assets === undefined
      ? Effect.succeed(undefined)
      : readSiteAssets({
          // What the source's build derived, with the props on top.
          ...built.assetsConfig,
          ...(typeof props.assets === "object" ? props.assets : {}),
          directory: built.assets,
        })
    : props.assets === undefined
      ? Effect.succeed(undefined)
      : readSiteAssets(props.assets);

/**
 * The Worker's script name: the pinned one, the one it already has, or the
 * normalized physical name for a new Worker. A pinned name that isn't
 * resolved yet reads as unknown.
 */
const scriptName = (
  id: string,
  instanceId: string,
  props: Props,
  output: WorkerAttributes | undefined,
): Effect.Effect<
  string | undefined,
  never,
  Effect.Services<ReturnType<typeof defaultScriptName>>
> => {
  if (props.name !== undefined) {
    return Effect.succeed(isResolved(props.name) ? props.name : undefined);
  }
  if (output !== undefined) {
    return Effect.succeed(output.workerName);
  }
  return defaultScriptName(id, instanceId);
};

/**
 * The Worker's script name as {@link scriptName} gives it, with the
 * normalized physical name in place of a pinned name that isn't resolved
 * yet. Props that are resolved always give their own name.
 */
const knownScriptName = (
  id: string,
  instanceId: string,
  props: Props,
  output: WorkerAttributes | undefined,
) =>
  scriptName(id, instanceId, props, output).pipe(
    Effect.flatMap((name) =>
      name === undefined ? defaultScriptName(id, instanceId) : Effect.succeed(name),
    ),
  );

/**
 * What Alchemy last recorded for the resource `fqn`: its attributes once a
 * create, update or replacement finished, else `undefined`.
 */
const recorded = Effect.fn(function* (fqn: string) {
  const stack = yield* Stack;
  const state = yield* yield* State;
  const persisted = yield* state.get({ stack: stack.name, stage: stack.stage, fqn });
  return persisted !== undefined &&
    isResourceState(persisted) &&
    (persisted.status === "created" ||
      persisted.status === "updated" ||
      persisted.status === "replaced")
    ? (persisted.attr as Record<string, unknown> | undefined)
    : undefined;
});

/**
 * The component of the Worker `fqn` when it deploys as its own App: one
 * with roots that Commit it.
 */
const ownComponentOf = Effect.fn(function* (fqn: string) {
  const component = componentOf(yield* Stack, fqn);
  return component.deploys ? component : undefined;
});

/**
 * Refuses, as {@link refuseForeignApp} does, to let the Worker create
 * its App under `script` when it is its component's primary Worker and someone else
 * owns an App of that name.
 */
const refuseForeignAppOf = Effect.fn(function* (
  client: Client.Client,
  worker: { id: string; fqn: string; instanceId: string },
  script: string,
) {
  if ((yield* ownComponentOf(worker.fqn))?.primary !== worker.fqn) {
    return;
  }
  yield* refuseForeignApp(client, worker, script);
});

/**
 * The App the root Worker `worker` of a component is recorded in, and
 * whether it still has to be bound to this stack ({@link needsBinding}); one
 * someone else owns is refused, so a plan fails before anything changes.
 */
const rootAppOf = Effect.fn(function* (
  client: Client.Client,
  worker: { id: string; fqn: string },
  output: WorkerAttributes | undefined,
) {
  if (!(yield* ownComponentOf(worker.fqn))?.roots.includes(worker.fqn)) {
    return undefined;
  }
  const recorded = recordedAppsOf(yield* recordedWorkersOf(yield* Stack));
  const app = namedApp(ownAppOf(output), recorded.get(worker.fqn))?.app;
  const view = app === undefined ? undefined : yield* client.getApp(app);
  return view === undefined
    ? undefined
    : { view, unbound: yield* needsBinding(client, worker, view) };
});

/**
 * The members `fqns` of a component, in that order, as Alchemy recorded
 * them. Each root reconciles after every member it binds, so a member a
 * root Commits has its record; one that has none was bound by a name
 * alone, which orders nothing, and is refused for the `root` Committing
 * it, else left out.
 */
const recordedMembers = Effect.fn(function* (
  fqns: readonly string[],
  apps: ReadonlyMap<string, string>,
  root: string | undefined,
) {
  const stack = yield* Stack;
  const others: Member[] = [];
  for (const member of fqns) {
    const attributes = (yield* recorded(member)) as WorkerAttributes | undefined;
    if (attributes === undefined) {
      if (root === undefined) {
        continue;
      }
      return yield* refuse(
        root,
        `Worker ${member}, which service bindings join to it in one App, hasn't been deployed before it, though this Worker Commits that App; bind that Worker by its own value or output, not a name, so it deploys first`,
      );
    }
    others.push({
      id: stack.resources[member]?.LogicalId ?? member,
      fqn: member,
      script: attributes.workerName,
      artifact: attributes.hash?.bundle,
      secrets: memberSecrets(attributes.secrets),
      workersDev: attributes.organism?.workersDev ?? true,
      hostnames: attributes.organism?.public?.hostnames ?? [],
      crons: attributes.crons ?? [],
      options: attributes.organism?.options,
      own: namedApp(attributes.organism, apps.get(member)),
    });
  }
  return others;
});

/**
 * Whether the Worker `fqn` is a root whose App's members differ from what it
 * last Committed ({@link membersChanged}).
 */
const outdatedRoot = Effect.fn(function* (
  client: Client.Client,
  fqn: string,
  own: OwnApp | undefined,
  view: Client.AppView | undefined,
) {
  const component = yield* ownComponentOf(fqn);
  if (component === undefined || !component.roots.includes(fqn)) {
    return false;
  }
  const members = yield* recordedMembers(component.workers, new Map(), undefined);
  return yield* membersChanged(client, yield* Stack, fqn, component, members, own, view);
});

/**
 * How long a reconcile may spend resolving the Queues its Consumers name,
 * state reads and waiting for new Queues included.
 */
const QUEUE_WAIT = Duration.minutes(2);
const QUEUE_POLL = Duration.millis(250);

/**
 * How long a root of a component with several waits for the other roots
 * this deploy reconciles to stage before giving up on its App's Commit.
 * It covers their builds and their own waits, such as for Queues.
 */
const ROOTS_WAIT = Duration.minutes(5);

/**
 * The current identity of the Queue `fqn`, as the Queue provider gives it
 * (its id and name are its name), or `undefined` while it isn't known.
 *
 * A Consumer depends on its Queue, but its Worker need not, so the Queue may
 * be created or replaced alongside the Worker. A pinned name is the Queue's
 * identity whatever state records, so a replacement that pins a new name is
 * seen at once. An unpinned name is generated when the Queue is created and
 * never changes, so the recorded one is current; a Queue created by this
 * deploy has none yet, and with `wait` the reconcile waits for Alchemy to
 * record it, however long that takes; {@link consumersWithin} bounds the
 * wait. A name pinned through another resource's output is read from the
 * record the same way.
 */
const queueIdentity = Effect.fn(function* (fqn: string, wait: boolean) {
  const stack = yield* Stack;
  const pinned = yield* resolveKnown(
    (stack.resources[fqn]?.Props as { name?: unknown } | undefined)?.name,
  );
  if (typeof pinned === "string") {
    return { queueId: pinned, queueName: pinned };
  }
  for (;;) {
    const attributes = yield* recorded(fqn);
    if (typeof attributes?.queueName === "string" || !wait) {
      return attributes;
    }
    yield* Effect.sleep(QUEUE_POLL);
  }
});

/**
 * The Worker's Queue Consumers in organismd's `queues.consumers` shape, read from
 * the stack's Consumer resources, or `undefined` while a Queue one of them
 * names isn't known yet. With `wait`, the reconcile waits for such a Queue.
 */
const consumersFor = Effect.fn(function* (fqn: string, script: string, wait: boolean) {
  const stack = yield* Stack;
  const consumers: Record<string, unknown>[] = [];
  for (const consumer of consumersOf(stack, fqn)) {
    // Resolved the way Alchemy resolves them for the Consumer, against this
    // Worker's name, each Queue's current identity, and anything else's
    // recorded attributes.
    const upstream: Record<string, unknown> = { [fqn]: { workerName: script } };
    for (const resource of Object.values(Output.upstreamAny(consumer.Props))) {
      if (resource.FQN !== fqn) {
        upstream[resource.FQN] =
          resource.Type === Cloudflare.Queues.Queue.Type
            ? yield* queueIdentity(resource.FQN, wait)
            : yield* recorded(resource.FQN);
      }
    }
    const exit = yield* Effect.exit(Output.evaluate(consumer.Props, upstream));
    if (Exit.isFailure(exit) || !isResolved(exit.value)) {
      return undefined;
    }
    consumers.push(consumerEntry(exit.value as Cloudflare.Queues.ConsumerProps));
  }
  return consumers;
});

/**
 * The Worker's Queue Consumers for a reconcile, waiting for the Queues they
 * name, or `undefined` when they aren't all known `within` one budget. The
 * budget covers every state read too, so a stalled state store can't hold
 * the deploy.
 *
 * @param fqn - The Worker's FQN.
 * @param script - The Worker's script name.
 * @param within - How long every Queue together may take.
 * @returns The consumer entries, or `undefined` once `within` runs out.
 */
export const consumersWithin = (fqn: string, script: string, within: Duration.Input) =>
  consumersFor(fqn, script, true).pipe(
    Effect.timeoutOption(within),
    Effect.map(Option.getOrUndefined),
  );

/**
 * The migrations of the D1 databases the Worker `fqn` binds, by database
 * name (`d1.ts`). A database's `migrations` that wait on another resource
 * are read from what Alchemy recorded for it, which it reconciled first.
 */
const d1MigrationsFor = Effect.fn(function* (fqn: string, rows: readonly BindingRow[]) {
  return yield* workerMigrations(yield* Stack, fqn, rows, (resource) =>
    recorded(resource.FQN).pipe(Effect.orDie),
  ).pipe(Effect.catch((refusal) => refuse(fqn, refusal)));
});

/**
 * The Worker built with its translated bindings, Queue Consumers, env
 * vars (each `Worker.URL` holding `selfUrl`), and static assets, which are
 * read afresh each time. Its digest covers its secrets too, which the
 * Artifact leaves out. With `planned`, a Website isn't built (see
 * {@link build}).
 */
const buildWithBindings = Effect.fn(function* (
  client: Client.Client,
  fqn: string,
  props: Props,
  rows: readonly BindingRow[],
  script: string,
  consumers: readonly Record<string, unknown>[],
  selfUrl: string | undefined,
  moves: ReturnType<typeof moveSteps>,
  planned = false,
) {
  const env = workerEnv(props.env, rows, selfUrl);
  const configured = withD1Migrations(
    withConfig(yield* build(fqn, props, rows, script, selfUrl, planned), {
      ...bindingConfig(rows, script, consumers, moves),
      ...envConfig(env),
    }),
    yield* d1MigrationsFor(fqn, rows),
  );
  const site: SiteAssets | undefined = yield* siteOf(props, configured);
  const built = site === undefined ? configured : withAssets(configured, site);
  // Keyed for the stack and stage, so the digest Alchemy records reveals
  // nothing about the secrets.
  const bindings = nativeBindings(env);
  const key = Object.keys(bindings).length === 0 ? undefined : yield* client.digestKey();
  const assetAware = yield* assetOnlyDeploy(fqn, withSecrets(built, bindings, key));
  const access = yield* workerAccessWithin(yield* Stack, fqn);
  // A module-less Artifact has no Worker to receive runtime bindings.
  const secrets = assetAware.artifact.module === undefined ? {} : bindings;
  if (access === undefined) return { ...assetAware, site, secrets };
  // Alchemy sees stable IDs in Worker props even when a Group's rules change.
  const digest = createHash("sha256")
    .update(JSON.stringify([assetAware.digest, access.digest]))
    .digest("hex");
  return { ...assetAware, site, digest, access, secrets };
});

/**
 * A digest of the Worker's assets, which Alchemy records as `hash.assets`.
 */
const assetsHash = (built: Built) =>
  built.artifact.assets === undefined
    ? undefined
    : createHash("sha256")
        .update(JSON.stringify([built.artifact.config.assets, built.artifact.assets]))
        .digest("hex");

/**
 * The Worker's synthetic attributes (ADR 0003) under the script name `name`,
 * with `durableObjectNamespaces` mapping each class `rows` host to its
 * namespace.
 */
const attributesOf = (
  name: string,
  rows: readonly BindingRow[],
  accountId: string,
  { tags, crons, hash, secrets }: Pick<WorkerAttributes, "tags" | "crons" | "hash" | "secrets">,
): WorkerAttributes => ({
  workerId: name,
  workerName: name,
  namespace: undefined,
  logpush: undefined,
  url: undefined,
  urls: [],
  domain: undefined,
  tags,
  durableObjectNamespaces: Object.fromEntries(
    hostedClasses(rows, name).map((className) => [className, `${name}:${className}`]),
  ),
  accountId,
  routes: [],
  crons,
  hash,
  secrets,
});

/**
 * The plan for a Worker that changes. Its `workerName` never changes in
 * place, but it stays out of the stable attributes here, so every resource
 * reading it, such as its Queue Consumers, plans an update too and is
 * checked again against the Worker it will be.
 */
const UPDATE = { action: "update" as const, stables: WORKER_STABLES };

/**
 * The live Worker provider: builds and stages the Worker as an Artifact.
 * The returned attributes are synthetic (ADR 0003): the worker id and name
 * are the script name, the account id is the Organism's id, the URL is
 * empty, crons are echoed back, `durableObjectNamespaces` maps each hosted
 * Durable Object class to its namespace, `hash.bundle` is the staged
 * Artifact's id, which the App Commits, and `secrets` holds the Worker's
 * Brokered secrets for its App to store.
 */
export const WorkerLive = () =>
  Provider.effect(
    Cloudflare.Worker,
    Effect.gen(function* () {
      // Reads git now, before anything is built, without waiting for it.
      const commitSource = sourceSince();
      const client = yield* Client.fromEnv().pipe(Effect.orDie);
      // Alchemy resolves the live provider during planning even when a Worker's
      // props are unresolved and it skips `read`. Reuse this status for URLs.
      const status = yield* Effect.cached(client.status());
      const { workerdCommitVersion, workerdWorkflowAliases, workerdDurableObjectMoves } =
        yield* status.pipe(Effect.orDie);
      if (workerdCommitVersion !== 1) {
        return yield* Effect.die(
          new Client.WorkerdCommitVersionError({
            message:
              "Organism: This provider is workerd-only and requires a daemon advertising workerdCommitVersion: 1 at GET /status.",
          }),
        );
      }
      const stack = yield* Stack;
      // Alchemy builds this provider before it resolves any Worker's bindings,
      // so the plan sees each Worker a root reaches by name as its upstream.
      Object.assign(stack.bindings, awaitNamedCallees(stack).bindings);
      const supportsWorkflowAliases = workerdWorkflowAliases === true;
      if (!supportsWorkflowAliases) {
        for (const resource of Object.values(stack.resources)) {
          if (resource.Type === Cloudflare.Worker.Type) {
            yield* refuseIf(
              resource.FQN,
              workflowAliasRefusal(declaredItemsOf(stack, resource.FQN), false),
            ).pipe(Effect.orDie);
          }
        }
      }
      const classMoves = yield* planClassMoves(client, workerdDurableObjectMoves === true).pipe(
        Effect.orDie,
      );
      // For the deletes of one command: the Workers whose delete began, the
      // App each member is in as the Worker Committing it last recorded, and
      // the Apps deleted, so concurrent deletes delete each App once.
      const deleting = new Set<string>();
      const handedOn = new Map<string, string>();
      const deletedApps = new Set<string>();
      // For the roots of a component with several: those this command's plan
      // leaves unchanged, which won't reconcile, and their meeting, keyed by
      // the component's primary Worker.
      const unchanged = new Set<string>();
      const roots = makeCoordinator<{ member: Member; root: Root }, Map<string, Deployed>>();
      /**
       * Refuses a `domain` the Organism can't serve, one without its public
       * endpoint or a hostname that isn't one label under its domains, a
       * `Worker.URL` the Organism gives no URL of the Worker's own, Service
       * or App tags on an Organism without Tailscale, and tailnet
       * destinations on one that can't hold the App to them.
       */
      const validateUrls = Effect.fn(function* (
        fqn: string,
        props: Props,
        rows: readonly BindingRow[],
      ) {
        const hostnames = hostnamesOf(props.domain);
        if (hostnames.length > 0) {
          yield* refuseIf(fqn, hostnamesRefusal(hostnames, yield* status));
        }
        const names = selfUrlNames(rows);
        if (names.length > 0) {
          yield* refuseIf(fqn, selfUrlRefusal(names, props, yield* status));
        }
        const tags = props.organism?.tailscale?.tags;
        if (tags !== undefined) {
          yield* refuseIf(fqn, tagsRefusal(tags, yield* status));
        }
        const appTags = props.organism?.tailscale?.appTags;
        if (appTags !== undefined) {
          yield* refuseIf(fqn, appTagsRefusal(appTags, yield* status));
        }
        const outbound = props.organism?.outbound;
        if (outbound !== undefined) {
          yield* refuseIf(fqn, outboundRefusal(outbound, yield* status));
        }
      });
      /**
       * The URL the Worker's `Worker.URL` bindings hold, known before the
       * build, or `undefined` when it binds none.
       */
      const selfUrlFor = Effect.fn(function* (
        props: Props,
        rows: readonly BindingRow[],
        script: string,
      ) {
        return selfUrlNames(rows).length === 0
          ? undefined
          : selfUrlOf(props, script, yield* status);
      });
      /**
       * Builds and stages the Worker; a member of its own App then records
       * it, and its roots Commit the App.
       */
      const reconcile = Effect.fn(function* ({
        id,
        fqn,
        instanceId,
        news,
        bindings,
        output,
      }: {
        id: string;
        fqn: string;
        instanceId: string;
        news: unknown;
        bindings: unknown;
        output: WorkerAttributes | undefined;
      }) {
        const props = news as Props;
        const rows = bindings as BindingRow[];
        const name = yield* knownScriptName(id, instanceId, props, output);
        // The plan checked these already; nothing unsupported is staged
        // even if a binding changed after planning.
        const classPlan = yield* classMoves.resolved({ fqn, rows, script: name });
        const departures = movedFrom(classPlan, fqn, name);
        yield* validate(fqn, props, rows, name, output, departures, true);
        yield* refuseIf(fqn, workflowAliasRefusal(itemsOf(rows), supportsWorkflowAliases));
        yield* refuseIf(
          fqn,
          pinnedNameRefusal(
            props.name,
            output?.workerName,
            yield* legacyPrimaryAlias(fqn, props.name, output?.workerName),
          ),
        );
        yield* validateUrls(fqn, props, rows);
        const consumers = yield* consumersWithin(fqn, name, QUEUE_WAIT);
        if (consumers === undefined) {
          return yield* refuse(
            fqn,
            `the Queues its Queue Consumers name were not all known within ${Duration.format(QUEUE_WAIT)}`,
          );
        }
        const moves = classPlan.get(fqn) ?? [];
        const built = yield* buildWithBindings(
          client,
          fqn,
          props,
          rows,
          name,
          consumers,
          yield* selfUrlFor(props, rows, name),
          moveSteps(moves),
        );
        if (built.site !== undefined) {
          yield* stageAssets(client, built.site);
        }
        const artifact = yield* client.stage(built.artifact);
        const attributes = attributesOf(name, rows, yield* client.organismId(), {
          tags: props.tags,
          crons: cronsOf(props, rows),
          hash: {
            assets: assetsHash(built),
            bundle: artifact,
            input: built.digest,
            additionalWorkspaces: undefined,
          },
          // Native bindings reach organismd only in Commit, never in the Artifact.
          secrets:
            Object.keys(built.secrets).length === 0 ? undefined : Redacted.make(built.secrets),
        });
        const component = yield* ownComponentOf(fqn);
        // No App holds this Worker's objects yet, so it records no retired
        // classes (`withClasses`).
        if (component === undefined) {
          return attributes;
        }
        // The App each member is in, as recorded before this deploy
        // removes any Worker, which may be the only one naming it.
        const apps = recordedAppsOf(yield* readRecordedWorkers(yield* Stack));
        const previous = namedApp(ownAppOf(output), apps.get(fqn));
        if (!component.roots.includes(fqn)) {
          const others = yield* recordedMembers(
            component.workers.filter((worker) => worker !== fqn),
            apps,
            undefined,
          );
          const own = yield* deployMember(
            client,
            {
              script: name,
              artifact,
              workersDev: workersDevOf(props),
              hostnames: hostnamesOf(props.domain),
              options: props.organism,
              serviceUrl: workersDevOf(props)
                ? serviceUrlOf(props, name, yield* status)
                : undefined,
            },
            others,
            previous,
          );
          return withClasses({ ...attributes, ...own }, rows, name, output, departures);
        }
        const member: Member = {
          id,
          fqn,
          script: name,
          artifact,
          secrets: built.secrets,
          workersDev: workersDevOf(props),
          hostnames: hostnamesOf(props.domain),
          crons: attributes.crons ?? [],
          options: props.organism,
          own: previous,
        };
        // Every root this deploy reconciles meets the others; the last to
        // arrive Commits the App with what each staged, and the rest of the
        // members as Alchemy recorded them.
        const deployed = yield* roots.meet(
          component.primary!,
          fqn,
          { member, root: { fqn, instanceId, previous } },
          component.roots.filter((root) => root === fqn || !unchanged.has(root)),
          ROOTS_WAIT,
          (arrived) =>
            Effect.gen(function* () {
              const recorded = yield* recordedMembers(
                component.workers.filter((worker) => !arrived.has(worker)),
                recordedAppsOf(yield* readRecordedWorkers(yield* Stack)),
                fqn,
              );
              const members = component.workers.flatMap(
                (worker) =>
                  arrived.get(worker)?.member ??
                  recorded.find((other) => other.fqn === worker) ??
                  [],
              );
              return yield* deployComponent(
                client,
                component,
                members,
                [...arrived.values()].map((arrival) => arrival.root),
                commitSource,
              );
            }),
        );
        return withClasses(
          { ...attributes, ...deployed.get(fqn)! },
          rows,
          name,
          output,
          departures,
        );
      });
      return {
        stables: ["workerId", "workerName", "accountId"],
        // For a create the engine calls `read` instead of `diff`, so the
        // plan-time checks and build happen here too, against the bindings
        // the stack has registered so far. There is no cloud script to
        // adopt, so it always reports whatever state already exists; an App
        // someone else owns under the name a component's primary Worker would create
        // is refused here unless the deploy adopts, and the root's
        // reconcile then takes the App over. A
        // destroy recovering an interrupted create also calls `read`; the
        // Worker isn't declared then, and there is nothing to check, but
        // the App its create left must still be found.
        read: Effect.fn(function* ({ id, fqn, instanceId, olds, output }) {
          // Alchemy reads an interrupted create back before its destroy, and
          // deletes only what the read finds. An App of the Worker's name it
          // owns is the interrupted create's, so the read reports it.
          const interrupted = Effect.fn(function* (script: string, rows: BindingRow[]) {
            return output === undefined &&
              (yield* ownedApp(client, { fqn, instanceId }, script)) !== undefined
              ? attributesOf(script, rows, yield* client.organismId(), {
                  tags: undefined,
                  crons: [],
                  hash: undefined,
                  secrets: undefined,
                })
              : output;
          });
          const stack = yield* Stack;
          if (stack.resources[fqn] === undefined) {
            const script =
              output === undefined
                ? yield* scriptName(id, instanceId, olds as Props, undefined)
                : undefined;
            return script === undefined ? output : yield* interrupted(script, []);
          }
          yield* refuseUnsupported();
          const props = olds as Props;
          const rows = (stack.bindings[fqn] ?? []) as BindingRow[];
          const script = yield* scriptName(id, instanceId, props, output);
          yield* validate(
            fqn,
            props,
            rows,
            script,
            output,
            movedFrom(classMoves.planned, fqn, script),
          );
          yield* validateUrls(fqn, props, rows);
          // A pinned name not resolved yet builds under the physical name,
          // for checking alone; the reconcile builds under the real one.
          const built = yield* build(
            fqn,
            props,
            rows,
            script ?? (yield* knownScriptName(id, instanceId, props, output)),
            script === undefined ? undefined : yield* selfUrlFor(props, rows, script),
          );
          yield* siteOf(props, built);
          if (script !== undefined && ownAppOf(output) === undefined) {
            yield* refuseForeignAppOf(client, { id, fqn, instanceId }, script);
            return yield* interrupted(script, rows);
          }
          return output;
        }),
        diff: Effect.fn(function* ({ id, fqn, instanceId, olds, news, newBindings, output }) {
          unchanged.delete(fqn);
          yield* refuseUnsupported();
          // Before the resolution check below, which a pin waiting on another
          // resource's output doesn't pass.
          yield* refuseIf(
            fqn,
            pinnedNameRefusal(
              (news as Props).name,
              output?.workerName,
              yield* legacyPrimaryAlias(fqn, (news as Props).name, output?.workerName),
            ),
          );
          const rootApp = yield* rootAppOf(client, { id, fqn }, output);
          const unbound = rootApp?.unbound ? rootApp.view : undefined;
          const update =
            unbound === undefined
              ? Effect.succeed(UPDATE)
              : refuseUnbound({ id, fqn }, unbound).pipe(Effect.as(UPDATE));
          const rows = newBindings as BindingRow[];
          // A `Worker.URL` or a resource in `env` is an Effect the plan never
          // resolves; its binding data carries it.
          if (!isResolved(withoutEnvEffects(news as Props))) {
            yield* refuseIf(
              fqn,
              refusalOf(rows, { script: output?.workerName, previousClasses: classesOf(output) }),
            );
            yield* warnRetirements(
              fqn,
              rows,
              output?.workerName,
              output,
              movedFrom(classMoves.planned, fqn, output?.workerName),
            );
            return yield* update;
          }
          const props = news as Props;
          const script = yield* knownScriptName(id, instanceId, props, output);
          const classPlan = yield* classMoves.resolved({ fqn, rows, script });
          yield* validate(fqn, props, rows, script, output, movedFrom(classPlan, fqn, script));
          yield* validateUrls(fqn, props, rows);
          if (!isResolved(newBindings)) {
            return yield* update;
          }
          // A Consumer whose Queue this deploy creates is new, so the Worker
          // changes.
          const consumers = yield* consumersFor(fqn, script, false);
          if (consumers === undefined) {
            return yield* update;
          }
          const selfUrl = yield* selfUrlFor(props, rows, script);
          const moves = moveSteps(classPlan.get(fqn) ?? []);
          // An unchanged Website plans no build; a changed one builds, so a
          // build an Organism can't deploy fails the plan.
          const planned = !isWebsite(props)
            ? undefined
            : yield* buildWithBindings(
                client,
                fqn,
                props,
                rows,
                script,
                consumers,
                selfUrl,
                moves,
                true,
              );
          const built =
            planned !== undefined && planned.digest === output?.hash?.input
              ? planned
              : yield* buildWithBindings(
                  client,
                  fqn,
                  props,
                  rows,
                  script,
                  consumers,
                  selfUrl,
                  moves,
                );
          const renamed = (olds as Props | undefined)?.name !== props.name;
          if (ownAppOf(output) === undefined) {
            yield* refuseForeignAppOf(client, { id, fqn, instanceId }, script);
          }
          const component = yield* ownComponentOf(fqn);
          const ownApp =
            component !== undefined &&
            ownAppChanged(
              props,
              namedApp(
                ownAppOf(output),
                recordedAppsOf(yield* recordedWorkersOf(yield* Stack)).get(fqn),
              ),
              component.roots.includes(fqn),
            );
          // Binding the App is a change of its own.
          const binds = unbound !== undefined && (yield* adopting(fqn));
          if (
            built.digest === output?.hash?.input &&
            !renamed &&
            !ownApp &&
            !binds &&
            !(yield* outdatedRoot(client, fqn, ownAppOf(output), rootApp?.view))
          ) {
            // A Worker whose last deploy didn't finish reconciles all the
            // same.
            if ((yield* recorded(fqn)) !== undefined) {
              unchanged.add(fqn);
            }
            return { action: "noop" } as const;
          }
          return yield* update;
        }),
        precreate: Effect.fn(function* ({ id, instanceId, news, bindings }) {
          const name = yield* knownScriptName(id, instanceId, news as Props, undefined);
          return attributesOf(name, bindings as BindingRow[], yield* client.organismId(), {
            tags: undefined,
            crons: [],
            hash: undefined,
            secrets: undefined,
          });
        }),
        reconcile: ({ id, fqn, instanceId, news, bindings, output }) =>
          reconcile({ id, fqn, instanceId, news, bindings, output }).pipe(
            // A failed member of a component with several roots ends their
            // meeting, so none waits for a Commit that can't happen.
            Effect.tapError(() =>
              Effect.gen(function* () {
                const component = yield* ownComponentOf(fqn);
                if (component !== undefined && component.roots.length > 1) {
                  yield* roots.abandon(component.primary!, fqn);
                }
              }),
            ),
          ),
        // Staged Artifacts are content-addressed and shared, so nothing else
        // is deleted; an App's delete removes the Deployment. A member of its
        // own App leaves it at the App's next Commit, which no longer
        // carries it, and the last member's delete deletes the App and its
        // Prefix: the last of its Workers the state records, but for those
        // whose delete already began. Callers are deleted before their
        // callees, so the Worker that Commits the App, the only one that may
        // know a member's App, goes first and hands that on. An App this
        // stack doesn't own is left alone, whatever the state records.
        delete: Effect.fn(function* ({ fqn, instanceId, output }) {
          const own = ownAppOf(output);
          if (own === undefined) {
            // A first deploy that failed after creating its App, its response
            // lost, recorded none: an App of its name it owns is its own.
            const app =
              output?.workerName === undefined
                ? undefined
                : yield* ownedApp(client, { fqn, instanceId }, output.workerName);
            if (app !== undefined) {
              yield* client.deleteApp(app);
            }
            return;
          }
          deleting.add(fqn);
          const recorded = yield* readRecordedWorkers(yield* Stack);
          // A replaced Worker's new generation, under the same FQN, stays.
          if (recorded.some((worker) => worker.fqn === fqn && worker.instanceId !== instanceId)) {
            deleting.delete(fqn);
            return;
          }
          const apps = recordedAppsOf(recorded);
          const appOf = (member: string) => apps.get(member) ?? handedOn.get(member);
          const app = own.app ?? appOf(fqn);
          if (app === undefined) {
            return yield* Effect.logWarning(
              `Organism: Worker ${fqn} records no App, so its delete leaves any App it was in`,
            );
          }
          for (const member of own.members ?? []) {
            handedOn.set(member, handedOn.get(member) ?? app);
          }
          const remaining = recorded.filter(
            (worker) => appOf(worker.fqn) === app && !deleting.has(worker.fqn),
          );
          // When the whole App is going, only its last member's delete asks
          // organismd, which refuses it for a protected App. The rows dropped
          // before that would be lost: a Worker created again gets another
          // script name, and so other Durable Objects, and a member that
          // records no App yet would leave nothing naming it. Refuse the
          // first delete instead.
          const { resources } = yield* Stack;
          if (
            remaining.length > 0 &&
            remaining.every((worker) => resources[worker.fqn] === undefined)
          ) {
            const view = yield* client.getApp(app);
            if (view?.protect === true && (yield* ownedByStack(view))) {
              return yield* new AppConflictError({
                message: `Organism: App ${app} is protected from deletion; turn protection off with \`organismctl app update ${app} --protect off\``,
              });
            }
          }
          if (remaining.length > 0 || deletedApps.has(app)) {
            return;
          }
          deletedApps.add(app);
          // The state may name an App this stack doesn't own.
          const view = yield* client.getApp(app);
          if (view === undefined) {
            return;
          }
          if (!(yield* ownedByStack(view))) {
            return yield* Effect.logWarning(
              `Organism: the state records Worker ${fqn} in App ${app}, which ${view.owner ?? "another"} owns, not this stack, so its delete leaves the App as it is`,
            );
          }
          yield* client.deleteApp(app);
        }),
      };
    }),
  );
