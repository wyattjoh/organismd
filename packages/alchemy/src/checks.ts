// What an Organism refuses to deploy, checked as early as a plan allows.
//
// Alchemy's planner calls a provider's `read` for a new resource only once
// its props are resolved, and never calls `diff` for one (alchemy
// `src/Plan.ts`: the create probe is gated on `isResolved(news)`, and a new
// resource becomes a `create` node without a diff). A new resource whose props
// wait on another resource's output would reach no plan-time check of its
// own. So every Organism provider's `read` and `diff` also sweeps the whole
// stack, checking each Organism resource's props and binding data. Each value
// is resolved the way Alchemy resolves it, with `Output.evaluate`, and only
// the values that wait on another resource's output are skipped.
import * as Cloudflare from "alchemy/Cloudflare";
import * as Output from "alchemy/Output";
import { Stack } from "alchemy/Stack";
import { isResourceState, State } from "alchemy/State";
import { isPlainData } from "alchemy/Util/data";
import * as Data from "effect/Data";
import * as Effect from "effect/Effect";
import * as Exit from "effect/Exit";
import * as Option from "effect/Option";
import type * as rolldown from "rolldown";
import { readSiteAssets } from "./assets.ts";
import {
  type BindingRow,
  containerItemsOf,
  crossWorkerRefusal,
  type Item,
  isSet,
  itemsOf,
  refusalOf,
  UNRESOLVED,
} from "./bindings.ts";
import { plannedModuleName } from "./build.ts";
import {
  assetFile,
  CONFIG_FILE,
  CONTAINER_TYPE,
  type ContainerProps,
  containerRefusal,
  imageRefusal,
  NODE_HEADROOM_MB,
  neededMemoryMb,
} from "./containers.ts";
import { envRefusal, workerEnv } from "./env.ts";
import { MAX_SCRIPT_NAME, isScriptName, normalizeScriptName } from "./name.ts";
import { ROUTER_SCRIPT } from "./router.ts";
import { SCHEDULED_ENTRYPOINT } from "./runtime.ts";
import {
  appSettingsRefusal,
  type Declaring,
  OPTION_KEYS,
  type OrganismWorkerOptions,
} from "./settings.ts";
import { selfUrlNames, selfUrlPropsRefusal, workersDevOf } from "./url.ts";

/**
 * A Worker that uses something an Organism can't deploy.
 */
export class UnsupportedWorkerError extends Data.TaggedError("UnsupportedWorkerError")<{
  readonly message: string;
}> {}

/**
 * A data resource that uses something an Organism can't provide.
 */
export class UnsupportedResourceError extends Data.TaggedError("UnsupportedResourceError")<{
  readonly message: string;
}> {}

/**
 * Worker props an Organism has no equivalent for, or that later work adds.
 */
const UNSUPPORTED_WORKER_PROPS = [
  "script",
  "namespace",
  "version",
  "preview",
  "routes",
  "access",
  "tailConsumers",
  "streamingTailConsumers",
  "rules",
] as const satisfies (keyof Cloudflare.WorkerProps)[];

/**
 * The `source` providers (Alchemy's Website kinds beyond Vite) an Organism
 * builds; every other one is refused, naming it. Each joins this list once a
 * stack test deploys it.
 */
const SUPPORTED_SOURCE_PROVIDERS: readonly string[] = [
  "@alchemy.run/frontend-frameworks/astro/source",
];

/**
 * Resolves `value` as far as it can be without any other resource's output:
 * plain data is walked, and every other value is evaluated as Alchemy would
 * (literals, and expressions over them, resolve; anything else, such as a
 * raw Effect, passes through as the provider would receive it). A value that
 * waits on another resource's output becomes {@link UNRESOLVED}.
 */
export const resolveKnown = (
  value: unknown,
  ancestors: ReadonlySet<object> = new Set(),
): Effect.Effect<unknown> => {
  if (isPlainData(value)) {
    if (ancestors.has(value)) {
      return Effect.succeed(undefined);
    }
    const nested = new Set(ancestors).add(value);
    if (Array.isArray(value)) {
      return Effect.forEach(value, (item) => resolveKnown(item, nested));
    }
    return Effect.forEach(Object.entries(value), ([key, item]) =>
      resolveKnown(item, nested).pipe(Effect.map((resolved) => [key, resolved] as const)),
    ).pipe(Effect.map(Object.fromEntries));
  }
  if (!Output.isExpr(value)) {
    return Effect.succeed(value);
  }
  // With no upstream outputs supplied, evaluating anything that needs one
  // fails, which is exactly what marks it unresolved.
  return (Output.evaluate(value, {}) as Effect.Effect<unknown, unknown>).pipe(
    Effect.exit,
    Effect.map((exit) => (Exit.isSuccess(exit) ? exit.value : UNRESOLVED)),
  );
};

/**
 * Why celld can't serve the Worker's `assets` as given, or `undefined` when
 * it can. celld's asset routing takes what Alchemy's does except the legacy
 * `serveDirectly`, and it checks `runWorkerFirst` routes the same way.
 */
const assetsRefusal = (assets: unknown): string | undefined => {
  if (assets === UNRESOLVED || typeof assets !== "object" || assets === null) {
    return undefined;
  }
  const { serveDirectly, runWorkerFirst } = assets as Cloudflare.AssetsConfig;
  if (serveDirectly !== undefined && (serveDirectly as unknown) !== UNRESOLVED) {
    return "`assets.serveDirectly` is not supported; use `assets.runWorkerFirst`";
  }
  if (!Array.isArray(runWorkerFirst)) {
    return undefined;
  }
  const routes = runWorkerFirst as unknown[];
  if (routes.includes(UNRESOLVED)) {
    return undefined;
  }
  const invalid = routes.find(
    (route, index) =>
      typeof route !== "string" ||
      route.length === 0 ||
      route.length > 100 ||
      /[\\\0]/.test(route) ||
      !(route.startsWith("/") || route.startsWith("!/")) ||
      routes.indexOf(route) !== index,
  );
  if (invalid !== undefined) {
    return `\`assets.runWorkerFirst\` route ${JSON.stringify(invalid)} is invalid; each route is unique, at most 100 characters, and starts with \`/\` or \`!/\``;
  }
  if (routes.length === 0 || routes.length > 100) {
    return "`assets.runWorkerFirst` takes 1 to 100 routes";
  }
  if (!routes.some((route) => (route as string).startsWith("/"))) {
    return "`assets.runWorkerFirst` needs at least one route that isn't excluded with `!`";
  }
  return undefined;
};

/**
 * The keys of a Worker's `domain` an Organism can't honor: it serves each
 * hostname from its own Public endpoint, so there are no zones, redirect
 * rules or previews.
 */
const UNSUPPORTED_DOMAIN_KEYS = ["redirects", "zone", "zoneId", "zoneName"] as const;

/**
 * Why `hostname`, from the Worker prop `prop`, isn't a DNS name, or
 * `undefined` when it is or isn't known yet.
 */
const hostnameRefusal = (prop: string, hostname: unknown) =>
  hostname === UNRESOLVED || (typeof hostname === "string" && isDnsName(hostname))
    ? undefined
    : `\`${prop}\`: ${JSON.stringify(hostname)} is not a valid DNS name`;

/**
 * Why an Organism can't serve the Worker's `domain` as given, or `undefined`
 * when it can. Whether each hostname is one label under one of the
 * Organism's `public.domains` only `GET /status` tells.
 */
const domainRefusal = (domain: unknown): string | undefined => {
  if (domain === UNRESOLVED || domain === undefined || domain === null) {
    return undefined;
  }
  if (typeof domain !== "object") {
    return hostnameRefusal("domain", domain);
  }
  const config = domain as Record<string, unknown>;
  const key =
    UNSUPPORTED_DOMAIN_KEYS.find((key) => isSet(config[key])) ??
    (config.previews === true ? "previews" : undefined);
  if (key !== undefined) {
    return `\`domain.${key}\` is not supported by an Organism`;
  }
  const aliases = config.aliases;
  return (
    hostnameRefusal("domain.name", config.name) ??
    (Array.isArray(aliases)
      ? aliases.map((alias) => hostnameRefusal("domain.aliases", alias)).find(Boolean)
      : undefined)
  );
};

/**
 * Why an Organism can't deploy a Worker with these props, or `undefined`
 * when it can. A value that is {@link UNRESOLVED} is skipped.
 *
 * @param props - The Worker's props.
 * @returns The first refusal.
 */
export const workerPropsRefusal = (props: Cloudflare.WorkerProps): string | undefined => {
  const key = UNSUPPORTED_WORKER_PROPS.find((key) => isSet(props[key]));
  if (key !== undefined) {
    return `\`${key}\` is not supported by an Organism`;
  }
  if (props.bundle === false) {
    return "`bundle: false` is not supported; an Organism always builds the Worker";
  }
  const provider = (props.source as { provider?: unknown } | undefined)?.provider;
  if (
    isSet(props.source) &&
    (provider as unknown) !== UNRESOLVED &&
    !SUPPORTED_SOURCE_PROVIDERS.includes(provider as string)
  ) {
    return `source provider ${String(provider)} is not supported by an Organism`;
  }
  if ((props.main as unknown) !== UNRESOLVED && !isSet(props.vite) && !isSet(props.source)) {
    // A Worker with assets and no `main` serves only its assets.
    if (typeof props.main !== "string" && isSet(props.assets)) {
      const assets = props.assets as unknown;
      const runWorkerFirst =
        typeof assets === "object" && assets !== null
          ? (assets as Cloudflare.AssetsConfig).runWorkerFirst
          : undefined;
      if (isSet(runWorkerFirst) && runWorkerFirst !== false) {
        return "`assets.runWorkerFirst` is not supported on an asset-only Worker, which runs no code";
      }
    } else if (typeof props.main !== "string" && (props.assets as unknown) !== UNRESOLVED) {
      return "`main` is required, or `assets` for an asset-only Worker";
    }
    if (props.main?.endsWith(".py")) {
      return "Python Workers are not supported";
    }
  }
  const refusal = assetsRefusal(props.assets) ?? domainRefusal(props.domain);
  if (refusal !== undefined) {
    return refusal;
  }
  if (
    typeof props.workersDev === "object" &&
    (props.workersDev as unknown) !== UNRESOLVED &&
    props.workersDev.previewsEnabled === true
  ) {
    return "`workersDev.previewsEnabled` is not supported by an Organism";
  }
  // Besides its Durable Object classes, an Effect-native Worker exports its
  // own handlers as `default`.
  const workflow = Object.entries(props.exports ?? {}).find(([, value]) =>
    Cloudflare.isWorkflowExport(value),
  );
  if (workflow !== undefined) {
    return `Workflow ${workflow[0]} is not supported`;
  }
  if (Object.hasOwn(props.exports ?? {}, SCHEDULED_ENTRYPOINT)) {
    return `export ${SCHEDULED_ENTRYPOINT} takes a name organism reserves for the entrypoint its App's router fires crons through; rename it`;
  }
  if (
    props.name !== undefined &&
    (props.name as unknown) !== UNRESOLVED &&
    !isScriptName(props.name)
  ) {
    return `name ${JSON.stringify(props.name)} is not a valid script name; use 1 to 63 lowercase letters, digits, or dashes, starting and ending with a letter or digit`;
  }
  return undefined;
};

/**
 * How an Organism checks one data resource type.
 */
export type DataCheck<Props> = {
  /**
   * What the resource is called in messages, such as `KV namespace`.
   */
  kind: string;
  /**
   * The binding type the stock binding layer records for it.
   */
  binding: string;
  /**
   * The name the resource's props pin, if any.
   */
  pinned: (props: Props) => string | undefined;
  /**
   * Why celld can't use `name`, or `undefined` when it can.
   */
  checkName: (name: string) => string | undefined;
  /**
   * Why an Organism can't honor the props, or `undefined` when it can.
   */
  checkProps: (props: Props) => string | undefined;
};

/**
 * celld's rule for a name that becomes a cell scope (KV, D1, and Queue): 1
 * to 255 ASCII letters, digits, and `_ - . : $`.
 */
const cellScopeName = (name: string) =>
  name.length > 0 &&
  name.length <= 255 &&
  name !== "." &&
  name !== ".." &&
  /^[A-Za-z0-9_.:$-]+$/.test(name)
    ? undefined
    : "use 1 to 255 ASCII letters, digits, and `_ - . : $`";

/**
 * celld's rule for an R2 bucket name, which becomes one key segment in the
 * App's Prefix.
 */
const bucketName = (name: string) =>
  /^[A-Za-z0-9_][A-Za-z0-9_-]{0,63}$/.test(name)
    ? undefined
    : "use 1 to 64 letters, digits, `-` and `_`, not starting with `-`";

/**
 * The first set prop in `keys`, as a refusal naming it.
 */
const unsupportedProp = (props: Record<string, unknown>, keys: readonly string[]) => {
  const key = keys.find((key) => {
    const value = props[key];
    return (
      value !== UNRESOLVED &&
      value !== undefined &&
      value !== false &&
      !(Array.isArray(value) && value.length === 0)
    );
  });
  return key === undefined ? undefined : `\`${key}\` is not supported by an Organism`;
};

const jurisdiction = (value: unknown) =>
  value !== UNRESOLVED && value !== undefined && value !== "default"
    ? `jurisdiction ${typeof value === "string" ? JSON.stringify(value) : "(not a string; an Effect prop reaches the provider unevaluated)"} is not supported; celld has none`
    : undefined;

/**
 * KV namespaces: named by their title.
 */
export const KV_CHECK: DataCheck<Cloudflare.KV.NamespaceProps> = {
  kind: "KV namespace",
  binding: "kv_namespace",
  pinned: (props) => props.title,
  checkName: cellScopeName,
  checkProps: () => undefined,
};

/**
 * D1 databases: named by their name, without migrations, imports or clones.
 */
export const D1_CHECK: DataCheck<Cloudflare.D1.DatabaseProps> = {
  kind: "D1 database",
  binding: "d1",
  pinned: (props) => props.name,
  checkName: cellScopeName,
  checkProps: (props) =>
    jurisdiction(props.jurisdiction) ??
    unsupportedProp(props as Record<string, unknown>, ["migrations", "importFiles", "clone"]),
};

/**
 * Queues: named by their name.
 */
export const QUEUE_CHECK: DataCheck<Cloudflare.Queues.QueueProps> = {
  kind: "Queue",
  binding: "queue",
  pinned: (props) => props.name,
  checkName: cellScopeName,
  checkProps: () => undefined,
};

/**
 * R2 buckets: named by their name, without a jurisdiction or any public
 * access, lifecycle or CORS settings.
 */
export const R2_CHECK: DataCheck<Cloudflare.R2.BucketProps> = {
  kind: "R2 bucket",
  binding: "r2_bucket",
  pinned: (props) => props.name,
  checkName: bucketName,
  checkProps: (props) =>
    jurisdiction(props.jurisdiction) ??
    unsupportedProp(props as Record<string, unknown>, [
      "domains",
      "publicAccess",
      "lifecycleRules",
      "cors",
    ]),
};

const DATA_CHECKS: Record<string, DataCheck<any>> = {
  [Cloudflare.KV.Namespace.Type]: KV_CHECK,
  [Cloudflare.D1.Database.Type]: D1_CHECK,
  [Cloudflare.Queues.Queue.Type]: QUEUE_CHECK,
  [Cloudflare.R2.Bucket.Type]: R2_CHECK,
};

/**
 * Why an Organism can't provide a data resource with these props and name,
 * or `undefined` when it can. Props that are {@link UNRESOLVED} are skipped,
 * as is a name that isn't known yet.
 *
 * @param check - The resource type's checks.
 * @param props - The resource's props.
 * @param name - The resource's name, when known.
 * @returns The first refusal.
 */
export const dataRefusal = <Props>(
  check: DataCheck<Props>,
  props: Props,
  name: string | undefined,
): string | undefined => {
  const propsRefusal = check.checkProps((props ?? {}) as Props);
  if (propsRefusal !== undefined) {
    return propsRefusal;
  }
  const nameRefusal = name === undefined ? undefined : check.checkName(name);
  return nameRefusal === undefined
    ? undefined
    : `name ${JSON.stringify(name)} is not one celld accepts; ${nameRefusal}`;
};

/**
 * The resources and binding data of a stack, as the checks read them.
 */
type Declared = {
  resources: Record<string, { Type: string; FQN: string; LogicalId: string; Props?: unknown }>;
  bindings: Record<string, readonly unknown[] | undefined>;
};

const propsOf = (resource: { Props?: unknown }) =>
  (resource.Props ?? {}) as Record<string, unknown>;

/**
 * The resource type of an `Organism.App`.
 */
export const APP_TYPE = "Organism.App";

/**
 * The FQN of the Primary Worker a declared App serves, or `undefined` when
 * its `worker` isn't a declared Worker.
 *
 * @param app - The App's declared resource.
 * @returns The Worker's FQN.
 */
export const primaryWorkerOf = (app: { Props?: unknown }) =>
  (propsOf(app).worker as { FQN?: string } | undefined)?.FQN;

/**
 * The FQN of the Worker in the stack that `value` names: a Worker's
 * `workerName` output (or an expression over it), or a literal naming a
 * Worker whose `name` prop pins it.
 *
 * @param stack - The stack's declared resources.
 * @param value - A declared value, such as a Consumer's `scriptName`.
 * @returns The Worker's FQN, or `undefined` when it names no Worker here.
 */
const workerNamedBy = (stack: Declared, value: unknown): string | undefined => {
  if (Output.isExpr(value)) {
    const workers = Object.values(Output.upstreamAny(value)).filter(
      (resource) => resource.Type === Cloudflare.Worker.Type,
    );
    return workers.length === 1 ? workers[0]!.FQN : undefined;
  }
  return typeof value === "string"
    ? Object.values(stack.resources).find(
        (resource) => resource.Type === Cloudflare.Worker.Type && propsOf(resource).name === value,
      )?.FQN
    : undefined;
};

/**
 * The Queue Consumer resources whose `scriptName` names the Worker `fqn`.
 *
 * @param stack - The stack's declared resources.
 * @param fqn - The consuming Worker's FQN.
 * @returns The Consumer resources, in declaration order.
 */
export const consumersOf = (stack: Declared, fqn: string) =>
  Object.values(stack.resources).filter(
    (resource) =>
      resource.Type === Cloudflare.Queues.Consumer.Type &&
      workerNamedBy(stack, propsOf(resource).scriptName) === fqn,
  );

/**
 * The FQNs of the Workers an App in the stack serves as its Primary Worker.
 */
const primariesOf = (stack: Declared) =>
  new Set(
    Object.values(stack.resources)
      .filter((resource) => resource.Type === APP_TYPE)
      .map(primaryWorkerOf)
      .filter((fqn) => fqn !== undefined),
  );

/**
 * Why a stack's Queue Consumers can't be deployed, or `undefined` when they
 * can: each must name a Worker its component deploys, whose own Artifact
 * carries the consumer, or one an `Organism.App` serves as its Primary
 * Worker, since only a Primary Worker's consumers are deployed there; and no
 * two may consume one queue, because celld delivers a queue to one consumer.
 */
const consumersRefusal = Effect.fn(function* (stack: Declared) {
  const primaries = primariesOf(stack);
  const consumed = new Map<string, string>();
  for (const resource of Object.values(stack.resources)) {
    if (resource.Type !== Cloudflare.Queues.Consumer.Type) {
      continue;
    }
    const declared = propsOf(resource);
    const worker = workerNamedBy(stack, declared.scriptName);
    if (worker === undefined) {
      return `Queue Consumer ${resource.FQN}: \`scriptName\` must be the \`workerName\` of a Worker in this stack`;
    }
    const component = componentOf(stack, worker);
    if (component !== undefined && component.committers.length === 0) {
      return `Queue Consumer ${resource.FQN}: Worker ${worker} is joined through service bindings to Workers no root reaches, whose App organism doesn't deploy yet; bind them from a Worker no other binds`;
    }
    if (component === undefined && !primaries.has(worker)) {
      return `Queue Consumer ${resource.FQN}: Worker ${worker} is no App's Primary Worker, and only a Primary Worker's consumers are deployed; pass it as an \`Organism.App\`'s \`worker\``;
    }
    const queueId = yield* resolveKnown(declared.queueId);
    const queue =
      typeof queueId === "string"
        ? `name ${queueId}`
        : Object.keys(Output.upstreamAny(declared.queueId)).sort().join(",");
    const other = queue === "" ? undefined : consumed.get(queue);
    if (other !== undefined) {
      return `Queue Consumers ${other} and ${resource.FQN} consume the same queue; celld delivers a queue to one consumer`;
    }
    consumed.set(queue, resource.FQN);
  }
  return undefined;
});

/**
 * The declared bindings of the Worker `fqn`, before any value resolves.
 */
const declaredItemsOf = (stack: Declared, fqn: string) =>
  itemsOf((stack.bindings[fqn] ?? []) as BindingRow[]);

/**
 * The FQN of the Worker hosting the class a Durable Object binding of the
 * Worker `fqn` reaches: `fqn` itself without a `scriptName`, else the Worker
 * its declared `scriptName` names, so a Worker this plan creates is found
 * before its name resolves.
 *
 * @returns The host's FQN, or `undefined` when the `scriptName` names no
 *   Worker in this stack.
 */
const hostOf = (stack: Declared, fqn: string, item: Item) =>
  item.scriptName === undefined ? fqn : workerNamedBy(stack, item.scriptName);

/**
 * The Durable Object classes the Worker `fqn` hosts, as its declared
 * bindings name them.
 */
const declaredClassesOf = (stack: Declared, fqn: string) =>
  new Set(
    declaredItemsOf(stack, fqn)
      .filter(
        (item) => item.type === "durable_object_namespace" && hostOf(stack, fqn, item) === fqn,
      )
      .map((item) => String(item.className ?? item.name)),
  );

/**
 * Why the Worker `fqn` can't reach its Durable Object classes, or
 * `undefined` when it can: a binding whose `scriptName` names another Worker
 * of the stack is refused, naming it, even while that Worker's name waits on
 * this plan.
 */
const crossWorkerClassRefusal = (stack: Declared, fqn: string) => {
  for (const item of declaredItemsOf(stack, fqn)) {
    if (item.type !== "durable_object_namespace") {
      continue;
    }
    const host = hostOf(stack, fqn, item);
    if (host !== undefined && host !== fqn) {
      return crossWorkerRefusal(item.name, String(item.className ?? item.name), host);
    }
  }
  return undefined;
};

/**
 * The FQNs of the Workers of the stack the Worker `fqn`'s service bindings
 * reach, in binding order.
 */
const boundWorkersOf = (stack: Declared, fqn: string) =>
  serviceEdgesOf(stack, fqn).map((edge) => edge.callee);

/**
 * A service binding between two Workers: the binding `name` of the Worker
 * `caller` reaches the Worker `callee`, each by FQN.
 */
type Edge = { caller: string; name: string; callee: string };

/**
 * The service bindings of the Worker `fqn` that reach Workers of the stack,
 * in binding order.
 */
const serviceEdgesOf = (stack: Declared, fqn: string): Edge[] =>
  declaredItemsOf(stack, fqn).flatMap((item) => {
    const callee = item.type === "service" ? workerNamedBy(stack, item.service) : undefined;
    return callee === undefined ? [] : [{ caller: fqn, name: item.name, callee }];
  });

/**
 * The FQNs of the Workers an App runs, in Commit order: every Worker of the
 * stack its Primary Worker reaches through service bindings, transitively,
 * each after the Workers it binds (callees before callers; a cycle is cut
 * where it closes), and the Primary Worker last.
 *
 * @param stack - The stack's declared resources.
 * @param primary - The Primary Worker's FQN.
 * @returns The Workers' FQNs, the Primary Worker's last.
 */
export const appWorkersOf = (stack: Declared, primary: string) => {
  const visited = new Set<string>();
  const ordered: string[] = [];
  const visit = (fqn: string) => {
    if (visited.has(fqn)) {
      return;
    }
    visited.add(fqn);
    boundWorkersOf(stack, fqn).forEach(visit);
    ordered.push(fqn);
  };
  visit(primary);
  return ordered;
};

/**
 * The Workers joined into one App by service bindings: a connected component
 * of the stack's undirected service-binding graph.
 */
export type Component = {
  /**
   * The FQNs of its Workers: with committers, in Commit order (callees
   * before callers, each root after the Workers it reaches, the roots by
   * logical ID), else by logical ID.
   */
  workers: string[];
  /**
   * Its roots, the Workers no other of its Workers binds, by logical ID.
   */
  roots: string[];
  /**
   * The Worker a new App is anchored on, whose script name it takes: the
   * single root, else the root whose logical ID sorts first; none for a
   * cycle without a root.
   */
  anchor: string | undefined;
  /**
   * The Workers that may Commit the App: its roots, when together they
   * reach every other Worker through service bindings, so each Worker
   * reconciles before some root. With several, the roots scheduled in a
   * deploy meet and one Commits for all (`coordinator.ts`). Empty when the
   * component isn't deployed yet.
   */
  committers: string[];
};

/**
 * The FQNs of the Workers an `Organism.App` of the stack serves.
 */
const appClaimedOf = (stack: Declared) =>
  new Set(
    Object.values(stack.resources).flatMap((resource) => {
      const primary = resource.Type === APP_TYPE ? primaryWorkerOf(resource) : undefined;
      return typeof primary === "string" ? appWorkersOf(stack, primary) : [];
    }),
  );

/**
 * The component of the Worker `fqn`: every Worker of the stack it is joined
 * to through service bindings in either direction, transitively. A component
 * one of whose Workers an `Organism.App` serves is that App's to deploy.
 *
 * @param stack - The stack's declared resources.
 * @param fqn - A Worker's FQN.
 * @returns The component, or `undefined` when an App serves one of its
 *   Workers.
 */
export const componentOf = (stack: Declared, fqn: string): Component | undefined => {
  const workers = Object.values(stack.resources).filter(
    (resource) => resource.Type === Cloudflare.Worker.Type,
  );
  const callees = new Map(workers.map((worker) => [worker.FQN, boundWorkersOf(stack, worker.FQN)]));
  const joined = new Set([fqn]);
  for (let grew = true; grew;) {
    grew = false;
    for (const [caller, bound] of callees) {
      const touches = joined.has(caller) || bound.some((callee) => joined.has(callee));
      for (const member of touches ? [caller, ...bound] : []) {
        if (!joined.has(member)) {
          joined.add(member);
          grew = true;
        }
      }
    }
  }
  const claimed = appClaimedOf(stack);
  if ([...joined].some((member) => claimed.has(member))) {
    return undefined;
  }
  const byLogicalId = [...joined].sort((a, b) =>
    (stack.resources[a]?.LogicalId ?? a).localeCompare(stack.resources[b]?.LogicalId ?? b),
  );
  const roots = byLogicalId.filter((member) =>
    [...joined].every((caller) => !(callees.get(caller) ?? []).includes(member)),
  );
  const reached = [...new Set(roots.flatMap((root) => appWorkersOf(stack, root)))];
  const committers = roots.length > 0 && reached.length === joined.size ? roots : [];
  return {
    workers: committers.length === 0 ? byLogicalId : reached,
    roots,
    anchor: roots[0],
    committers,
  };
};

/**
 * Every component of the stack's Workers that no `Organism.App` serves, each
 * once.
 *
 * @param stack - The stack's declared resources.
 * @returns The components.
 */
export const componentsOf = (stack: Declared) => {
  const seen = new Set<string>();
  const components: Component[] = [];
  for (const resource of Object.values(stack.resources)) {
    if (resource.Type !== Cloudflare.Worker.Type || seen.has(resource.FQN)) {
      continue;
    }
    const component = componentOf(stack, resource.FQN);
    component?.workers.forEach((fqn) => seen.add(fqn));
    if (component !== undefined) {
      components.push(component);
    }
  }
  return components;
};

/**
 * How a component's App is named in messages: by its anchor, else its first
 * Worker.
 */
const componentLabel = (component: Component) =>
  `App of Worker ${component.anchor ?? component.workers[0]}`;

/**
 * A Worker the stack's state records as a member of its own App, as its last
 * deploy left it.
 */
export type RecordedWorker = {
  fqn: string;
  logicalId: string;
  instanceId: string;
  script: string;
  /**
   * Its App's name as it recorded it; a member deployed before its App was
   * named records none.
   */
  app: string | undefined;
  /**
   * For the Worker that Commits its App: the FQNs of every member it last
   * Committed.
   */
  members: string[];
  /**
   * Its service bindings, each with the script it reached.
   */
  services: { name: string; script: string }[];
};

/**
 * Every Worker the stack's state records as a member of its own App, read
 * afresh. A Worker whose delete is under way is no longer one.
 */
export const readRecordedWorkers = Effect.fn(function* (stack: { name: string; stage: string }) {
  const state = yield* yield* State;
  const fqns = yield* state.list({ stack: stack.name, stage: stack.stage });
  const rows = yield* Effect.forEach(
    fqns,
    (fqn) => state.get({ stack: stack.name, stage: stack.stage, fqn }),
    { concurrency: 16 },
  );
  return rows.flatMap((row): RecordedWorker[] => {
    if (
      !isResourceState(row) ||
      row.resourceType !== Cloudflare.Worker.Type ||
      row.status === "deleting"
    ) {
      return [];
    }
    const own = row.attr?.organism as
      | { app?: string | undefined; members?: string[] | undefined }
      | undefined;
    if (own === undefined) {
      return [];
    }
    return [
      {
        fqn: row.fqn,
        logicalId: row.logicalId,
        instanceId: row.instanceId,
        script: String(row.attr?.workerName),
        app: own.app,
        members: own.members ?? [],
        services: itemsOf((row.bindings ?? []) as BindingRow[]).flatMap((item) =>
          item.type === "service" && typeof item.service === "string"
            ? [{ name: item.name, script: item.service }]
            : [],
        ),
      },
    ];
  });
});

// The sweep reads the recorded Workers once per command: each command
// declares its stack anew, and its plan judges against the state it began
// with.
const recordedByStack = new WeakMap<object, readonly RecordedWorker[]>();

/**
 * The Workers the state of `stack` recorded when the command began, or none
 * when there is no state to read.
 */
const recordedWorkersOf = Effect.fn(function* (stack: { name: string; stage: string }) {
  const cached = recordedByStack.get(stack);
  if (cached !== undefined) {
    return cached;
  }
  const recorded = Option.isSome(yield* Effect.serviceOption(State))
    ? yield* readRecordedWorkers(stack)
    : [];
  recordedByStack.set(stack, recorded);
  return recorded;
});

/**
 * The App each recorded Worker belongs to, by FQN: the name it recorded,
 * else that of the Worker that last Committed it.
 *
 * @param recorded - The recorded Workers.
 * @returns Each Worker's App, for those whose App is known.
 */
export const recordedAppsOf = (recorded: readonly RecordedWorker[]) => {
  const apps = new Map<string, string>();
  for (const worker of recorded) {
    if (worker.app !== undefined) {
      apps.set(worker.fqn, worker.app);
    }
  }
  for (const worker of recorded) {
    for (const member of worker.app === undefined ? [] : worker.members) {
      if (!apps.has(member)) {
        apps.set(member, worker.app!);
      }
    }
  }
  return apps;
};

/**
 * The service bindings between Workers that `edges` list, from `from` to
 * `to` either way, or none when they aren't joined.
 */
const pathBetween = (edges: readonly Edge[], from: string, to: string): Edge[] => {
  const via = new Map<string, Edge | undefined>([[from, undefined]]);
  for (const queue = [from]; queue.length > 0 && !via.has(to);) {
    const at = queue.shift()!;
    for (const edge of edges) {
      const next = edge.caller === at ? edge.callee : edge.callee === at ? edge.caller : undefined;
      if (next !== undefined && !via.has(next)) {
        via.set(next, edge);
        queue.push(next);
      }
    }
  }
  const path: Edge[] = [];
  for (let at = to, edge = via.get(to); edge !== undefined; edge = via.get(at)) {
    path.unshift(edge);
    at = edge.caller === at ? edge.callee : edge.caller;
  }
  return path;
};

const sameEdge = (a: Edge) => (b: Edge) =>
  a.caller === b.caller && a.name === b.name && a.callee === b.callee;

/**
 * Why the stack's service bindings would move a deployed Worker to another
 * App, or `undefined` when they keep every one in the App its state records.
 * An App's Prefix holds its Workers' data, which stays behind, so a new
 * binding joining two deployed Apps, and a removed binding or Worker
 * splitting one, are refused, naming the Workers and the binding or Worker.
 *
 * @param stack - The stack's declared resources.
 * @param recorded - The Workers its state records.
 * @returns The refusal, or `undefined`.
 */
export const regroupingRefusal = (stack: Declared, recorded: readonly RecordedWorker[]) => {
  const apps = recordedAppsOf(recorded);
  const nameOf = (fqn: string) =>
    stack.resources[fqn]?.LogicalId ??
    recorded.find((worker) => worker.fqn === fqn)?.logicalId ??
    fqn;
  const describe = (edge: Edge) => `binding ${edge.name} of Worker ${nameOf(edge.caller)}`;
  const declaredEdges = Object.values(stack.resources)
    .filter((resource) => resource.Type === Cloudflare.Worker.Type)
    .flatMap((resource) => serviceEdgesOf(stack, resource.FQN));
  const byScript = new Map(recorded.map((worker) => [worker.script, worker.fqn]));
  const recordedEdges = recorded.flatMap((worker) =>
    worker.services.flatMap(({ name, script }) => {
      const callee = byScript.get(script);
      return callee === undefined ? [] : [{ caller: worker.fqn, name, callee }];
    }),
  );
  const components = componentsOf(stack);
  for (const component of components) {
    const deployed = component.workers
      .filter((fqn) => apps.has(fqn))
      .sort((a, b) => nameOf(a).localeCompare(nameOf(b)));
    const [first] = deployed;
    const other = deployed.find((fqn) => apps.get(fqn) !== apps.get(first!));
    if (first === undefined || other === undefined) {
      continue;
    }
    const path = pathBetween(declaredEdges, first, other);
    const added = path.filter((edge) => !recordedEdges.some(sameEdge(edge)));
    return `Workers ${nameOf(first)} and ${nameOf(other)} belong to Apps ${apps.get(first)} and ${apps.get(other)}, which service ${(added.length > 0 ? added : path).map(describe).join(", ")} would join into one App; a deployed Worker can't move to another App, whose Prefix doesn't hold its data, so remove the binding`;
  }
  const componentOfWorker = new Map(
    components.flatMap((component) => component.workers.map((fqn) => [fqn, component] as const)),
  );
  const firstOfApp = new Map<string, string>();
  for (const fqn of Object.keys(stack.resources)) {
    const app = apps.get(fqn);
    const component = componentOfWorker.get(fqn);
    if (app === undefined || component === undefined) {
      continue;
    }
    const first = firstOfApp.get(app);
    if (first === undefined) {
      firstOfApp.set(app, fqn);
      continue;
    }
    if (componentOfWorker.get(first) === component) {
      continue;
    }
    const path = pathBetween(recordedEdges, first, fqn);
    const removed = path.flatMap((edge) =>
      [edge.caller, edge.callee].filter((end) => stack.resources[end] === undefined),
    );
    const cause =
      removed.length > 0
        ? `removing Worker ${[...new Set(removed)].map(nameOf).join(", ")}`
        : `removing service ${path
            .filter((edge) => !declaredEdges.some(sameEdge(edge)))
            .map(describe)
            .join(", ")}`;
    return `App ${app} would split, since Workers ${nameOf(first)} and ${nameOf(fqn)} would no longer be joined by service bindings after ${cause}; a deployed Worker can't move to another App, whose Prefix doesn't hold its data, so keep them joined`;
  }
  return undefined;
};

/**
 * Describes the target of a service binding that names no Worker of the
 * stack.
 */
const describeTarget = (value: unknown) => {
  if (typeof value === "string") {
    return JSON.stringify(value);
  }
  const upstream = Output.isExpr(value) ? Object.keys(Output.upstreamAny(value)).sort() : [];
  return upstream.length === 0 ? "a value" : `an output of ${upstream.join(", ")}`;
};

/**
 * Why the Worker `fqn`'s service bindings can't be deployed, or `undefined`
 * when they can: each must reach a Worker of this stack, which its App
 * Commits with it.
 */
const serviceTargetRefusal = (stack: Declared, fqn: string) => {
  for (const item of declaredItemsOf(stack, fqn)) {
    if (item.type === "service" && workerNamedBy(stack, item.service) === undefined) {
      return `service binding ${item.name} reaches ${describeTarget(item.service)}, which is no Worker in this stack; an App Commits only Workers of its own stack, so declare that Worker here`;
    }
  }
  return undefined;
};

/**
 * The FQNs of the Co-hosted Workers an App's resource recorded when it was
 * declared.
 */
const declaredCohostedOf = (app: { Props?: unknown }) =>
  ((propsOf(app).cohosted as { FQN?: string }[] | undefined) ?? []).map((worker) => worker.FQN);

/**
 * Whether the Worker `fqn` belongs to an App with more than one Worker, an
 * `Organism.App`'s or its component's, so that App's router, not celld, fires
 * its crons.
 *
 * @param stack - The stack's declared resources.
 * @param fqn - The Worker's FQN.
 * @returns Whether the Worker is one of a routed App's.
 */
export const isRoutedWorker = (stack: Declared, fqn: string) =>
  (componentOf(stack, fqn)?.workers.length ?? 0) > 1 ||
  Object.values(stack.resources).some((app) => {
    const primary = app.Type === APP_TYPE ? primaryWorkerOf(app) : undefined;
    if (typeof primary !== "string") {
      return false;
    }
    const workers = appWorkersOf(stack, primary);
    return workers.length > 1 && workers.includes(fqn);
  });

/**
 * Why an App's Workers can't be Committed together, or `undefined` when
 * they can: one Worker belongs to one App, so a Worker reachable from two
 * Apps' Primary Workers is refused; the App must have been declared after
 * the bindings that reach its Co-hosted Workers, or it wouldn't Commit them.
 */
const appWorkersRefusal = (stack: Declared) => {
  const owners = new Map<string, string>();
  for (const app of Object.values(stack.resources)) {
    const primary = app.Type === APP_TYPE ? primaryWorkerOf(app) : undefined;
    if (typeof primary !== "string") {
      continue;
    }
    const workers = appWorkersOf(stack, primary);
    for (const fqn of workers) {
      const other = owners.get(fqn);
      if (other !== undefined) {
        return `Worker ${fqn} is reached from the Primary Workers of both App ${other} and App ${app.FQN}, but one Worker belongs to one App; give each App its own Worker`;
      }
      owners.set(fqn, app.FQN);
    }
    const cohosted = workers.slice(0, -1);
    const declared = declaredCohostedOf(app);
    if (cohosted.join("\0") !== declared.join("\0")) {
      return `App ${app.FQN}: its Primary Worker reaches ${cohosted.length === 0 ? "no other Worker" : `Workers ${cohosted.join(", ")}`} through service bindings, but the App was declared when it reached ${declared.length === 0 ? "none" : declared.join(", ")}; declare \`Organism.App\` after its Workers and their bindings`;
    }
  }
  return undefined;
};

/**
 * The App `app`'s Worker Services as declared: each Service name with the
 * FQN of the Worker it names, `undefined` for a value that is no declared
 * Worker.
 */
const declaredWorkerServicesOf = (app: { Props?: unknown }) => {
  const declared = propsOf(app).workerServices;
  return typeof declared === "object" && declared !== null
    ? Object.entries(declared).map(
        ([name, worker]) => [name, (worker as { FQN?: string } | undefined)?.FQN] as const,
      )
    : [];
};

/**
 * A stack's declared resources, with the stack's name and stage.
 */
type Staged = Declared & { name: string; stage: string };

/**
 * How Alchemy's physical name of the resource `logicalId` starts, before its
 * instance suffix, normalized as `defaultScriptName` does: a name that
 * doesn't start so can't be that resource's default name. A name too long
 * for a script keeps only the head that Alchemy's 8-character hash and
 * 16-character suffix leave room for.
 */
const defaultNameStart = (stack: Staged, logicalId: string) => {
  const prefix = `${stack.name}-${logicalId}-${stack.stage}-`.toLowerCase();
  const kept =
    prefix.length + 16 > MAX_SCRIPT_NAME ? prefix.slice(0, MAX_SCRIPT_NAME - 24) : prefix;
  return normalizeScriptName(kept);
};

/**
 * Why the stack's Apps' Worker Services and routers can't be deployed, or
 * `undefined` when they can: each Service name must be a valid name, unique
 * across the Apps' names and Worker Services, and name one of its
 * App's Workers; and an App with more than one Worker, which a router
 * serves, can't be pinned to the router's script name or have a Worker
 * pinned to it. An App without a pinned name gets a generated one, whose
 * instance suffix isn't known until it is created, so a Service name that
 * starts like it is refused.
 */
const workerServicesRefusal = (stack: Staged) => {
  const taken = new Map<string, string>();
  const generated: [start: string, app: string][] = [];
  const apps = Object.values(stack.resources).filter((resource) => resource.Type === APP_TYPE);
  for (const app of apps) {
    const pinned = propsOf(app).name;
    if (typeof pinned === "string") {
      taken.set(pinned, `App ${app.FQN}'s name`);
    } else if (pinned === undefined) {
      generated.push([defaultNameStart(stack, app.LogicalId), app.FQN]);
    }
  }
  for (const app of apps) {
    const primary = primaryWorkerOf(app);
    const workers = typeof primary === "string" ? appWorkersOf(stack, primary) : [];
    for (const [name, fqn] of declaredWorkerServicesOf(app)) {
      if (!isScriptName(name)) {
        return `App ${app.FQN}: Worker Service ${JSON.stringify(name)} is not a valid Service name; use 1 to 63 lowercase letters, digits, or dashes, starting and ending with a letter or digit`;
      }
      const other = taken.get(name);
      if (other !== undefined) {
        return `App ${app.FQN}: Worker Service ${name} is also ${other}, but each names one Tailscale Service, svc:${name}; choose another name`;
      }
      const like = generated.find(([start]) => start !== "" && name.startsWith(start));
      if (like !== undefined) {
        return `App ${app.FQN}: Worker Service ${name} starts like the name generated for App ${like[1]}, which it could equal, but each names one Tailscale Service; choose another name or pin the App's \`name\``;
      }
      taken.set(name, `a Worker Service of App ${app.FQN}`);
      if (fqn === undefined || (workers.length > 0 && !workers.includes(fqn))) {
        return `App ${app.FQN}: Worker Service ${name} names ${fqn === undefined ? "something that isn't a Worker" : `Worker ${fqn}`}, which isn't one of the App's Workers; name its Primary Worker or a Worker it binds`;
      }
    }
    if (workers.length < 2) {
      continue;
    }
    if (propsOf(app).name === ROUTER_SCRIPT) {
      return `App ${app.FQN} has more than one Worker, so its router deploys under the script ${ROUTER_SCRIPT}, which the App can't be named; pin another name`;
    }
    const named = workers.find((fqn) => propsOf(stack.resources[fqn] ?? {}).name === ROUTER_SCRIPT);
    if (named !== undefined) {
      return `App ${app.FQN}: Worker ${named} is named ${ROUTER_SCRIPT}, which the App's router deploys under, since the App has more than one Worker; rename the Worker`;
    }
  }
  for (const component of componentsOf(stack)) {
    const named = component.workers.find(
      (fqn) => propsOf(stack.resources[fqn] ?? {}).name === ROUTER_SCRIPT,
    );
    if (component.workers.length > 1 && named !== undefined) {
      return `Worker ${named} is named ${ROUTER_SCRIPT}, which the router of its App deploys under, since service bindings join it to other Workers; rename the Worker`;
    }
  }
  return undefined;
};

/**
 * Why an App's Workers can't run together, or `undefined` when they can:
 * celld keeps one Durable Object class registry per App and fails a
 * generation that declares a class twice, which leaves its Node unable to
 * start, so two of its Workers hosting one class are refused, naming both.
 */
const sharedClassRefusal = (stack: Declared) => {
  for (const component of componentsOf(stack)) {
    const hosts = new Map<string, string>();
    for (const fqn of component.workers) {
      for (const className of declaredClassesOf(stack, fqn)) {
        const other = hosts.get(className);
        if (other !== undefined) {
          return `${componentLabel(component)}: Workers ${other} and ${fqn} both host Durable Object class ${className}, and celld runs one class of a name per App; host it on one Worker, expose RPC methods on it that use the class, and call them through \`bindWorker\``;
        }
        hosts.set(className, fqn);
      }
    }
  }
  for (const app of Object.values(stack.resources)) {
    // A `worker` that is another resource's output isn't a declared Worker.
    const primary = app.Type === APP_TYPE ? primaryWorkerOf(app) : undefined;
    if (typeof primary !== "string") {
      continue;
    }
    const hosts = new Map<string, string>();
    for (const fqn of appWorkersOf(stack, primary)) {
      for (const className of declaredClassesOf(stack, fqn)) {
        const other = hosts.get(className);
        if (other !== undefined) {
          return `App ${app.FQN}: Workers ${other} and ${fqn} both host Durable Object class ${className}, and celld runs one class of a name per App; host it on one Worker, expose RPC methods on it that use the class, and call them through \`bindWorker\``;
        }
        hosts.set(className, fqn);
      }
    }
  }
  return undefined;
};

/**
 * Why the Workers of a component can't share their App's settings: two of
 * them giving one App-wide `organism` setting different values, naming
 * both. A value waiting on another resource is checked in reconcile.
 */
const appSettingsSweep = Effect.fn(function* (stack: Declared) {
  for (const component of componentsOf(stack)) {
    const members: Declaring[] = [];
    for (const fqn of component.workers) {
      const options = yield* resolveKnown(propsOf(stack.resources[fqn] ?? {}).organism);
      members.push({
        id: stack.resources[fqn]?.LogicalId ?? fqn,
        options: isPlainData(options) ? (options as OrganismWorkerOptions) : undefined,
      });
    }
    const refusal = appSettingsRefusal(members, (value) => value === UNRESOLVED);
    if (refusal !== undefined) {
      return `${componentLabel(component)}: ${refusal}`;
    }
  }
  return undefined;
});

/**
 * The Container resources bound to the Worker `fqn`'s classes, each with the
 * class, found through the `hash` each Container binding records on the
 * Worker. A Container bound twice to one class counts once.
 *
 * @param stack - The stack's declared resources.
 * @param fqn - The Worker's FQN.
 * @returns The Containers, in binding order.
 */
export const containersOf = (stack: Declared, fqn: string) => {
  const found = new Map<string, { className: string; resource: Declared["resources"][string] }>();
  for (const { className, hash } of containerItemsOf((stack.bindings[fqn] ?? []) as BindingRow[])) {
    if (!Output.isExpr(hash)) {
      continue;
    }
    for (const resource of Object.values(Output.upstreamAny(hash))) {
      if (resource.Type === CONTAINER_TYPE) {
        found.set(`${String(className)}\0${resource.FQN}`, {
          className: String(className),
          resource,
        });
      }
    }
  }
  return [...found.values()];
};

/**
 * The files organismd will materialize for the Worker with these props that
 * a plan already knows: `wrangler.json`, the module (unless its name takes
 * building), and each asset. Wasm names take building too, so the Worker
 * provider checks them against the built Artifact before staging it.
 */
const plannedFiles = Effect.fn(function* (props: Record<string, unknown>) {
  const module = plannedModuleName(
    (props.build as { output?: rolldown.OutputOptions } | undefined)?.output,
  );
  const assets = props.assets as Cloudflare.WorkerAssetsConfig | undefined;
  // An asset directory the Worker's own checks will refuse lists nothing.
  const site =
    assets === undefined || (assets as unknown) === UNRESOLVED
      ? undefined
      : yield* readSiteAssets(assets).pipe(Effect.catch(() => Effect.succeed(undefined)));
  return [
    ...(module === undefined ? [] : [module]),
    CONFIG_FILE,
    ...(site?.files ?? []).map((file) => assetFile(file.path)),
  ];
});

/**
 * Why an image of the Worker's Containers names a file organismd will
 * materialize for it, which celld would take for a Dockerfile, or
 * `undefined` when none does.
 */
const containerImagesRefusal = Effect.fn(function* (
  stack: Declared,
  fqn: string,
  props: Record<string, unknown>,
) {
  const containers = containersOf(stack, fqn);
  if (containers.length === 0) {
    return undefined;
  }
  const files = yield* plannedFiles(props);
  for (const { className, resource } of containers) {
    const image = yield* resolveKnown(propsOf(resource).image);
    const refusal = typeof image === "string" ? imageRefusal(image, files) : undefined;
    if (refusal !== undefined) {
      return `Container class ${className}: ${refusal}`;
    }
  }
  return undefined;
});

/**
 * Why a Worker's Containers can't all run, or `undefined` when they can:
 * celld runs one container per class, so two Containers bound to one class
 * are refused, naming both.
 */
const containerClassRefusal = (stack: Declared, fqn: string) => {
  const byClass = new Map<string, string>();
  for (const { className, resource } of containersOf(stack, fqn)) {
    const other = byClass.get(className);
    if (other !== undefined) {
      return `Container class ${className} is declared by two Containers (${other} and ${resource.LogicalId}); celld runs one container per class, so bind one Container to it`;
    }
    byClass.set(className, resource.LogicalId);
  }
  return undefined;
};

/**
 * Why an App's Nodes can't run its Workers' containers, or `undefined` when
 * they can or its memory isn't set: a Node counts each running container's
 * instance-type memory against its own limit, so an explicit memory (an
 * `Organism.App`'s `memoryMb`, or a component member's `organism.memoryMb`)
 * must hold the largest instance type plus celld itself, as organismd checks
 * at Commit. An App on an automatic share is checked by organismd alone,
 * since only it knows the share.
 */
const containerMemoryRefusal = Effect.fn(function* (stack: Declared) {
  const apps: Array<{ label: string; setting: string; memoryMb: unknown; workers: string[] }> = [];
  for (const app of Object.values(stack.resources)) {
    const worker = app.Type === APP_TYPE ? primaryWorkerOf(app) : undefined;
    if (worker !== undefined) {
      apps.push({
        label: `App ${app.FQN}`,
        setting: "memoryMb",
        memoryMb: yield* resolveKnown(propsOf(app).memoryMb),
        workers: [worker],
      });
    }
  }
  for (const component of componentsOf(stack)) {
    let memoryMb: unknown;
    for (const fqn of component.workers) {
      const options = yield* resolveKnown(propsOf(stack.resources[fqn] ?? {}).organism);
      memoryMb ??= isPlainData(options)
        ? yield* resolveKnown((options as OrganismWorkerOptions).memoryMb)
        : undefined;
    }
    apps.push({
      label: componentLabel(component),
      setting: "organism.memoryMb",
      memoryMb,
      workers: component.workers,
    });
  }
  for (const { label, setting, memoryMb, workers } of apps) {
    if (typeof memoryMb !== "number") {
      continue;
    }
    const shown = setting === "memoryMb" ? "" : ` (\`${setting}\`)`;
    for (const { resource: container } of workers.flatMap((fqn) => containersOf(stack, fqn))) {
      const instanceType = yield* resolveKnown(propsOf(container).instanceType);
      if (instanceType === UNRESOLVED) {
        continue;
      }
      const needed = neededMemoryMb(instanceType as string | undefined);
      if (needed !== undefined && memoryMb < needed) {
        return `${label}: its Node has ${memoryMb} MB of memory${shown}, but Container ${container.LogicalId}'s instance type ${String(instanceType ?? "lite")} needs ${needed} MB: the instance type's memory plus ${NODE_HEADROOM_MB} MB for celld itself; raise \`${setting}\` or pick a smaller \`instanceType\``;
      }
    }
  }
  return undefined;
});

/**
 * Tailscale's tag form, as organismd checks it: `tag:`, a letter, then
 * letters, digits and hyphens.
 */
const TAG = /^tag:[A-Za-z][A-Za-z0-9-]*$/;

/**
 * A DNS name as organismd checks it: dot-separated labels of 1 to 63
 * letters, digits and inner hyphens, at most 253 characters in all, with an
 * optional trailing dot.
 */
const DNS_LABEL = /^[A-Za-z0-9](?:[A-Za-z0-9-]{0,61}[A-Za-z0-9])?$/;
const MAX_DNS_NAME = 253;

const isDnsName = (name: string) => {
  const bare = name.endsWith(".") ? name.slice(0, -1) : name;
  return bare.length <= MAX_DNS_NAME && bare.split(".").every((label) => DNS_LABEL.test(label));
};

/**
 * Why organismd would refuse an App's `public.hostname`, or `undefined`
 * when it wouldn't for its form. Whether it is one label under one of the
 * Organism's `public.domains` only organismd knows.
 */
const publicHostnameRefusal = (props: Record<string, unknown>): string | undefined => {
  const endpoint = props.public;
  const hostname =
    typeof endpoint === "object" && endpoint !== null
      ? (endpoint as { hostname?: unknown }).hostname
      : undefined;
  if (hostname === undefined || hostname === UNRESOLVED) {
    return undefined;
  }
  return typeof hostname === "string" && isDnsName(hostname)
    ? undefined
    : `\`public.hostname\`: ${JSON.stringify(hostname)} is not a valid DNS name`;
};

/**
 * Why organismd would refuse an App's `tailscale.tags`, or `undefined`.
 * `prefix` names where the `tailscale` key is.
 */
const tailscaleTagsRefusal = (props: Record<string, unknown>, prefix = ""): string | undefined => {
  const tailscale = props.tailscale;
  const tags =
    typeof tailscale === "object" && tailscale !== null
      ? (tailscale as { tags?: unknown }).tags
      : undefined;
  if (tags === undefined || tags === UNRESOLVED) {
    return undefined;
  }
  if (!Array.isArray(tags)) {
    return `\`${prefix}tailscale.tags\` must be a list of tags`;
  }
  if (tags.length === 0) {
    return `\`${prefix}tailscale.tags\` must name at least one tag`;
  }
  const bad = tags.find((tag) => tag !== UNRESOLVED && (typeof tag !== "string" || !TAG.test(tag)));
  return bad === undefined
    ? undefined
    : `\`${prefix}tailscale.tags\`: ${JSON.stringify(bad)} is not a tag; use the form tag:name`;
};

/**
 * Why an Organism can't apply a Worker's `organism` settings, or `undefined`
 * when it can: each key must be one it knows, and its Service tags must be
 * tags of a Service the Worker has. organismd checks the rest.
 */
const organismOptionsRefusal = (props: Cloudflare.WorkerProps): string | undefined => {
  const options = props.organism as unknown;
  if (options === undefined || options === UNRESOLVED) {
    return undefined;
  }
  if (!isPlainData(options) || Array.isArray(options)) {
    return "`organism` must be an object of settings";
  }
  const unknown = Object.keys(options).find(
    (key) => !(OPTION_KEYS as readonly string[]).includes(key),
  );
  if (unknown !== undefined) {
    return `\`organism.${unknown}\` is not a setting; use ${OPTION_KEYS.slice(0, -1).join(", ")} or ${OPTION_KEYS.at(-1)}`;
  }
  const refusal = tailscaleTagsRefusal(options as Record<string, unknown>, "organism.");
  if (refusal !== undefined) {
    return refusal;
  }
  const tailscale = (options as OrganismWorkerOptions).tailscale as unknown;
  const tags = isPlainData(tailscale) ? (tailscale as { tags?: unknown }).tags : undefined;
  const workersDev = props.workersDev as unknown;
  return tags !== undefined && workersDev !== UNRESOLVED && !workersDevOf(props)
    ? "`organism.tailscale.tags` tags the Worker's own Tailscale Service, which `workersDev: false` leaves it without"
    : undefined;
};

/**
 * Why organismd would refuse an App's props, or `undefined` when it
 * wouldn't: each of its service's `tailscale.tags` must be a `tag:name`, a
 * list must name at least one, and its `public.hostname` must be a DNS name.
 */
export const appPropsRefusal = (props: Record<string, unknown>): string | undefined =>
  tailscaleTagsRefusal(props) ?? publicHostnameRefusal(props);

/**
 * `refusal` prefixed with `label`, which names what it refuses, or
 * `undefined` without one.
 */
const labelled = (label: string, refusal: string | undefined) =>
  refusal === undefined ? undefined : `${label}: ${refusal}`;

/**
 * Why an Organism can't deploy the Worker `fqn` with these props: its props,
 * Containers, binding data or env values, each resolved as far as a plan
 * allows.
 */
const workerRefusal = Effect.fn(function* (
  stack: Declared,
  fqn: string,
  props: Record<string, unknown>,
) {
  const rows = (yield* resolveKnown(stack.bindings[fqn] ?? [])) as BindingRow[];
  const selfUrls = selfUrlNames(rows);
  return (
    workerPropsRefusal(props as Cloudflare.WorkerProps) ??
    organismOptionsRefusal(props as Cloudflare.WorkerProps) ??
    (isSet(props.organism) && (componentOf(stack, fqn)?.committers.length ?? 0) === 0
      ? "`organism` is supported only on a Worker that is its own App, not one an `Organism.App` serves or one no root reaches; set the App's own props"
      : undefined) ??
    // Only a Worker its component deploys as its own App gets its own
    // exposure in its App's Commit, and so its own URL; an `Organism.App`
    // has `public.hostname`.
    (isSet(props.domain) && (componentOf(stack, fqn)?.committers.length ?? 0) === 0
      ? "`domain` is supported only on a Worker that is its own App, not one an `Organism.App` serves or one no root reaches; use the App's `public.hostname`"
      : undefined) ??
    (selfUrls.length > 0 && (componentOf(stack, fqn)?.committers.length ?? 0) === 0
      ? `\`Worker.URL\` (${selfUrls.join(", ")}) is supported only on a Worker that is its own App, not one an \`Organism.App\` serves or one no root reaches`
      : undefined) ??
    selfUrlPropsRefusal(selfUrls, props as Cloudflare.WorkerProps) ??
    containerClassRefusal(stack, fqn) ??
    crossWorkerClassRefusal(stack, fqn) ??
    serviceTargetRefusal(stack, fqn) ??
    (yield* containerImagesRefusal(stack, fqn, props)) ??
    refusalOf(rows, {
      script: typeof props.name === "string" ? props.name : undefined,
      previousClasses: [],
    }) ??
    envRefusal(workerEnv(props.env as Record<string, unknown> | undefined, rows))
  );
});

/**
 * Why an Organism can't deploy an App, a Container or a data resource with
 * these props, naming it, or `undefined` when it can or the resource is none
 * of those.
 */
const resourceRefusal = (
  resource: Declared["resources"][string],
  props: Record<string, unknown>,
): string | undefined => {
  if (resource.Type === APP_TYPE) {
    return labelled(`App ${resource.FQN}`, appPropsRefusal(props));
  }
  if (resource.Type === CONTAINER_TYPE) {
    return labelled(`Container ${resource.LogicalId}`, containerRefusal(props as ContainerProps));
  }
  const check = DATA_CHECKS[resource.Type];
  if (check === undefined) {
    return undefined;
  }
  const pinned = check.pinned(props);
  return labelled(
    `${check.kind} ${resource.LogicalId}`,
    dataRefusal(check, props, typeof pinned === "string" ? pinned : undefined),
  );
};

const unsupportedResource = (refusal: string) =>
  Effect.fail(new UnsupportedResourceError({ message: `Organism: ${refusal}` }));

/**
 * Fails on the first Organism resource in the stack that an Organism can't
 * deploy: a Worker's props or binding data, a service binding reaching no
 * Worker of the stack, a Queue Consumer, a Worker two Apps reach, an App
 * declared before its Co-hosted Workers' bindings, a Worker Service name that is invalid, taken or
 * names no Worker of its App, a routed App or Worker taking the router's
 * script name, two of an App's or a component's Workers hosting one Durable
 * Object class, a component Worker taking the router's script name, a Container's
 * props or an App too small for its containers, an App's service tags or
 * public hostname, or a data resource's props or pinned name. Values waiting on another
 * resource's output are skipped; the resource's own checks see them once
 * they are resolved.
 */
export const refuseUnsupported = Effect.fn(function* () {
  const stack = yield* Stack;
  const stackRefusal =
    (yield* consumersRefusal(stack)) ??
    appWorkersRefusal(stack) ??
    workerServicesRefusal(stack) ??
    sharedClassRefusal(stack) ??
    (yield* appSettingsSweep(stack)) ??
    regroupingRefusal(stack, yield* recordedWorkersOf(stack)) ??
    (yield* containerMemoryRefusal(stack));
  if (stackRefusal !== undefined) {
    return yield* unsupportedResource(stackRefusal);
  }
  for (const resource of Object.values(stack.resources)) {
    const props = (yield* resolveKnown(resource.Props ?? {})) as Record<string, unknown>;
    if (resource.Type === Cloudflare.Worker.Type) {
      const refusal = yield* workerRefusal(stack, resource.FQN, props);
      if (refusal !== undefined) {
        return yield* new UnsupportedWorkerError({
          message: `Organism: Worker ${resource.FQN}: ${refusal}`,
        });
      }
      continue;
    }
    const refusal = resourceRefusal(resource, props);
    if (refusal !== undefined) {
      return yield* unsupportedResource(refusal);
    }
  }
});

/**
 * Sweeps the stack with {@link refuseUnsupported} while the resource `fqn`
 * is declared in it. A destroy recovering an interrupted create reads a
 * resource the stack no longer declares, and there is nothing to check then.
 */
export const refuseUnsupportedIfDeclared = Effect.fn(function* (fqn: string) {
  if ((yield* Stack).resources[fqn] !== undefined) {
    yield* refuseUnsupported();
  }
});
