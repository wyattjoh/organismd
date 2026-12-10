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
import { createHash } from "node:crypto";
import * as Cloudflare from "@alchemy.run/cloudflare";
import { isResolved } from "alchemy/Diff";
import * as Output from "alchemy/Output";
import { Stack } from "alchemy/Stack";
import { isPlainData } from "alchemy/Util/data";
import * as Data from "effect/Data";
import * as Effect from "effect/Effect";
import * as Exit from "effect/Exit";
import type * as rolldown from "rolldown";
import { readSiteAssets } from "./assets.ts";
import {
  type BindingRow,
  containerItemsOf,
  crossWorkerRefusal,
  isIgnoredSet,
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
  cloudflareOnlyProps,
  containerRefusal,
  imageRefusal,
  NODE_HEADROOM_MB,
  neededMemoryMb,
} from "./containers.ts";
import {
  databasesOf,
  migrationsInput,
  migrationsKey,
  migrationsRefusal,
  readMigrations,
  twoResourcesRefusal,
} from "./d1.ts";
import { envRefusal, workerEnv } from "./env.ts";
import {
  accessKindOf,
  type AccessStack,
  type Component,
  componentOf,
  componentsOf,
  type Declared,
  declaredItemsOf,
  localAccessId,
  propsOf,
  recordedWorkersOf,
  regroupingRefusal,
  workerNamedBy,
} from "./graph.ts";
import { isScriptName } from "./name.ts";
import { needsRouter, ROUTER_SCRIPT } from "./router.ts";
import { SCHEDULED_ENTRYPOINT } from "./runtime.ts";
import {
  appSettingsRefusal,
  type Declaring,
  OPTION_KEYS,
  type OrganismWorkerOptions,
  tagsPropsRefusal,
} from "./settings.ts";
import { domainRefusal, selfUrlLabel, selfUrlNames, selfUrlPropsRefusal } from "./url.ts";
import { backfillWarnings } from "./domain.ts";
import { ignoredPropsWarning, planWarning } from "./warnings.ts";
import { compileWorkerAccess, type LocalAccessResources } from "./worker-access.ts";
import {
  crossWorkerWorkflowSweep,
  duplicateWorkflowRefusal,
  WORKFLOW_TYPE,
  workflowHostingRefusal,
  workflowPropsRefusal,
  workflowRemovalWarnings,
} from "./workflows.ts";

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
  "tailConsumers",
  "streamingTailConsumers",
  "rules",
] as const satisfies (keyof Cloudflare.WorkerProps)[];

/**
 * Worker props that tune Cloudflare features an Organism doesn't have, so a
 * plan warns that they have no effect. A Worker's layers can set `cache` and
 * `observability` in its binding data too (`Cloudflare.cache()`,
 * `Cloudflare.Telemetry()`).
 */
const CLOUDFLARE_ONLY_WORKER_PROPS = [
  "logpush",
  "observability",
  "cache",
  "limits",
  "placement",
  "codeUpdateStrategy",
] as const satisfies (keyof Cloudflare.WorkerProps)[];

/**
 * The plan warnings for the Worker `fqn`: one naming the Cloudflare-only
 * settings its props or binding data set, and one for each Durable Object
 * class whose binding chooses a `storage` backend.
 */
const workerWarnings = (
  fqn: string,
  props: Record<string, unknown>,
  rows: readonly BindingRow[],
) => {
  const ignored = CLOUDFLARE_ONLY_WORKER_PROPS.filter(
    (key) =>
      isIgnoredSet(props[key]) ||
      rows.some((row) => isIgnoredSet((row.data as Record<string, unknown> | undefined)?.[key])),
  );
  const stored = new Set(
    itemsOf(rows)
      .filter((item) => item.type === "durable_object_namespace" && isSet(item.storage))
      .map((item) => String(item.className ?? item.name)),
  );
  return [
    ignoredPropsWarning(`Worker ${fqn}`, ignored),
    ...[...stored]
      .sort()
      .map((className) =>
        ignoredPropsWarning(`Durable Object class ${className} of Worker ${fqn}`, ["storage"]),
      ),
  ];
};

/**
 * `Cloudflare.Website.Foldkit`'s `source` provider (a `vite` Website before
 * Alchemy beta.88), which builds a Foldkit app with Vite.
 */
export const FOLDKIT_SOURCE_PROVIDER = "@alchemy.run/frontend-frameworks/foldkit/source";

/**
 * `Cloudflare.Website.EffectUI`'s `source` provider (new in Alchemy beta.88),
 * which builds an Effect UI app with Vite and `HtmlServerVite`.
 */
export const EFFECT_UI_SOURCE_PROVIDER = "@alchemy.run/frontend-frameworks/effect-ui/source";

/**
 * The `source` providers that build with Vite, so their build sees a Vite
 * Website's `VITE_`-prefixed env.
 */
export const VITE_SOURCE_PROVIDERS: readonly string[] = [
  FOLDKIT_SOURCE_PROVIDER,
  EFFECT_UI_SOURCE_PROVIDER,
];

/**
 * The `source` providers (Alchemy's Website kinds beyond Vite) an Organism
 * builds; every other one is refused, naming it. Each joins this list once a
 * stack test deploys it.
 */
const SUPPORTED_SOURCE_PROVIDERS: readonly string[] = [
  "@alchemy.run/frontend-frameworks/astro/source",
  ...VITE_SOURCE_PROVIDERS,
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

const accessDeclarations = Effect.fn(function* (stack: AccessStack) {
  const declarations = Object.values(stack.resources).flatMap((resource) => {
    const kind = accessKindOf(resource.Type);
    return kind === undefined
      ? []
      : [{ resource, kind, id: localAccessId(stack, kind, resource.FQN) }];
  });
  // The plan may not have created the Access resources yet. Only expose
  // their stable local identities to policy expressions, never state or
  // a Cloudflare account's outputs.
  const upstream = Object.fromEntries(
    declarations.map(({ resource, kind, id }) => [
      resource.FQN,
      kind === "policy" ? { policyId: id } : { groupId: id },
    ]),
  );
  const resolve = (input: unknown, owner: string) =>
    Output.evaluateAvailable(input, upstream).pipe(
      Effect.mapError(
        (error) =>
          new UnsupportedResourceError({
            message: `${owner}: cannot resolve local Access props: ${error.message}`,
          }),
      ),
    );
  const policies = new Map<string, unknown>();
  const groups = new Map<string, unknown>();
  for (const { resource, kind, id } of declarations) {
    (kind === "policy" ? policies : groups).set(
      id,
      yield* resolve(propsOf(resource), resource.FQN),
    );
  }
  return { declarations, resolve, local: { policies, groups } };
});

const compileAccess = (fqn: string, input: unknown, local: LocalAccessResources) =>
  Effect.try({
    try: () => compileWorkerAccess(fqn, input, local),
    catch: (error) =>
      new UnsupportedWorkerError({
        message: String(error instanceof Error ? error.message : error),
      }),
  });

const declaredWorkerAccess = Effect.fn(function* (
  fqn: string,
  input: unknown,
  graph: Effect.Success<ReturnType<typeof accessDeclarations>>,
) {
  const resolved = yield* graph.resolve(input, `Worker ${fqn}`);
  // A present but unresolved gate must not become an absent one.
  return yield* compileAccess(fqn, resolved ?? null, graph.local);
});

/** Recognize only the dedicated Application Alchemy synthesizes for an inline Worker gate. */
export const isWorkerAccessEnrollment = (stack: Declared, fqn: string): boolean => {
  if (!fqn.endsWith("/Access")) return false;
  const owner = fqn.slice(0, -"/Access".length);
  const worker = stack.resources[owner];
  const application = propsOf(stack.resources[fqn] ?? {});
  if (
    worker?.Type !== Cloudflare.Worker.Type ||
    propsOf(worker).access === undefined ||
    application.type !== "self_hosted"
  )
    return false;
  if (
    Object.keys(application).some(
      (key) =>
        ![
          "type",
          "name",
          "policies",
          "sessionDuration",
          "allowedIdps",
          "autoRedirectToIdentity",
          "appLauncherVisible",
        ].includes(key),
    )
  )
    return false;
  const rows = (stack.bindings[fqn] ?? []) as readonly BindingRow[];
  if (rows.length !== 1 || rows[0]?.sid !== `enroll:${owner}` || Array.isArray(rows[0].data))
    return false;
  const destinations = (
    rows[0].data as { destinations?: { type?: unknown; workerId?: unknown }[] } | undefined
  )?.destinations;
  return (
    Array.isArray(destinations) &&
    destinations.length === 2 &&
    destinations.every((destination, index) => {
      const id = destination.workerId;
      return (
        destination.type === (index === 0 ? "worker" : "preview_worker") &&
        Output.isPropExpr(id) &&
        id.identifier === "workerId" &&
        Output.isResourceExpr(id.expr) &&
        id.expr.src.FQN === owner
      );
    })
  );
};

/** Compiled policy and its normalized dependency digest for one Worker. */
export const workerAccessWithin = Effect.fn(function* (stack: AccessStack, fqn: string) {
  const input = propsOf(stack.resources[fqn] ?? {}).access;
  if (input === undefined) return undefined;
  const policy = yield* declaredWorkerAccess(fqn, input, yield* accessDeclarations(stack));
  if (policy === undefined) return undefined;
  return { policy, digest: createHash("sha256").update(JSON.stringify(policy)).digest("hex") };
});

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
 * The legacy App's actual primary script and the Worker name its state recorded.
 * Only a same-stack/stage legacy primary state lookup may supply this evidence.
 */
export type LegacyPrimaryAlias = {
  appName: string;
  primaryWorkerName: string;
};

/**
 * Why a deployed Worker's pinned `name` may not change to `pinned`, or
 * `undefined` when it may. Its Durable Object namespaces are keyed by its
 * script name, so a rename would move its data to a new script. A Worker
 * with no deployed name (`current`), no pin, or a pin still waiting on
 * another resource's output isn't refused here.
 *
 * @param pinned - The Worker's pinned `name`, if any.
 * @param current - The script name recorded for the Worker, if any.
 * @param legacyPrimary - Verified legacy-primary alias evidence, if any.
 * @returns The refusal's message, or `undefined`.
 */
export const pinnedNameRefusal = (
  pinned: unknown,
  current: string | undefined,
  legacyPrimary: LegacyPrimaryAlias | undefined = undefined,
) => {
  if (
    current === undefined ||
    pinned === undefined ||
    !isResolved(pinned) ||
    (pinned as string) === current
  ) {
    return undefined;
  }
  // The legacy daemon already deployed its primary under the App's name;
  // matching that alias preserves namespaces rather than renaming them.
  if (
    typeof current === "string" &&
    current.length > 0 &&
    typeof pinned === "string" &&
    isScriptName(pinned) &&
    legacyPrimary?.appName === pinned &&
    legacyPrimary.primaryWorkerName === current
  ) {
    return undefined;
  }
  return `its pinned name ${JSON.stringify(pinned)} would replace the name it is deployed under, ${JSON.stringify(current)}, moving its Durable Object namespaces to a new script; keep the name ${JSON.stringify(current)}, or remove the Worker, which deletes its data, and deploy it again as ${JSON.stringify(pinned)}`;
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
 * D1 databases: named by their name, without imports or clones; their
 * migrations' table must be one celld takes, and the sweep reads their files
 * (`d1MigrationsRefusal`).
 */
export const D1_CHECK: DataCheck<Cloudflare.D1.DatabaseProps> = {
  kind: "D1 database",
  binding: "d1",
  pinned: (props) => props.name,
  checkName: cellScopeName,
  checkProps: (props) =>
    jurisdiction(props.jurisdiction) ??
    unsupportedProp(props as Record<string, unknown>, ["importFiles", "clone"]) ??
    migrationsRefusal(migrationsInput(props.migrations)),
};

/**
 * Queues: named by their name, without a jurisdiction or any queue-level
 * retention or delivery settings, which celld has none of.
 */
export const QUEUE_CHECK: DataCheck<Cloudflare.Queues.QueueProps> = {
  kind: "Queue",
  binding: "queue",
  pinned: (props) => props.name,
  checkName: cellScopeName,
  checkProps: (props) =>
    jurisdiction(props.jurisdiction) ??
    unsupportedProp(props as Record<string, unknown>, [
      "messageRetentionPeriod",
      "deliveryDelay",
      "deliveryPaused",
    ]),
};

/**
 * R2 buckets: named by their name, without a jurisdiction or any public
 * access, lifecycle, CORS or Local Uploads settings.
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
      "localUploads",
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
 * Why a stack's Queue Consumers can't be deployed, or `undefined` when they
 * can: each must name a Worker its component deploys, whose own Artifact
 * carries the consumer; and no two may consume one queue, because celld delivers a queue to one consumer.
 */
const consumersRefusal = Effect.fn(function* (stack: Declared) {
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
    if (!componentOf(stack, worker).deploys) {
      return `Queue Consumer ${resource.FQN}: Worker ${worker} is joined through service bindings to Workers no root reaches, whose App organism doesn't deploy yet; bind them from a Worker no other binds`;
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
 * How a component's App is named in messages: by its anchor, else its first
 * Worker.
 */
const componentLabel = (component: Component) =>
  `App of Worker ${component.anchor ?? component.workers[0]}`;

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

const componentHasAccess = (stack: Declared, workers: readonly string[]) =>
  workers.some((fqn) => propsOf(stack.resources[fqn] ?? {}).access !== undefined);

/** Whether the App has multiple members or any Worker declares a gate. */
export const isRoutedWorker = (stack: Declared, fqn: string) => {
  const { workers } = componentOf(stack, fqn);
  return needsRouter(workers.length, componentHasAccess(stack, workers));
};

/** The routed asset wrapper cannot reproduce a worker-first asset order. */
export const accessAssetOrderRefusal = (stack: Declared, fqn: string, assets: unknown) => {
  if (typeof assets !== "object" || assets === null) return;
  const mode = (assets as { runWorkerFirst?: unknown }).runWorkerFirst;
  if (mode === undefined || mode === false || mode === UNRESOLVED) return;
  if (componentHasAccess(stack, componentOf(stack, fqn).workers)) {
    return "`assets.runWorkerFirst` is not supported in an App routed for Worker Access";
  }
};

/** A routed App cannot give a member the reserved router script name. */
const routerNameRefusal = (stack: Declared) => {
  for (const component of componentsOf(stack)) {
    const named = component.workers.find(
      (fqn) => propsOf(stack.resources[fqn] ?? {}).name === ROUTER_SCRIPT,
    );
    if (
      named !== undefined &&
      needsRouter(component.workers.length, componentHasAccess(stack, component.workers))
    ) {
      return `Worker ${named} is named ${ROUTER_SCRIPT}, which the router of its App deploys under; rename the Worker`;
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
  return undefined;
};

/**
 * Why an App's Workers can't apply their D1 migrations, or `undefined` when
 * they can: two of them giving one database (one name) different migration
 * files, contents or table, naming both, since a database has one schema
 * history, as organismd refuses at Commit. A Worker binding the database
 * without migrations gives it none; a name or migrations waiting on another
 * resource, and migrations its own check refuses, are skipped.
 */
const d1MigrationsSweep = Effect.fn(function* (stack: Declared) {
  for (const component of componentsOf(stack)) {
    const given = new Map<string, { fqn: string; key: string }>();
    for (const fqn of component.workers) {
      for (const { resource } of databasesOf(stack, fqn)) {
        const props = propsOf(resource);
        const name = yield* resolveKnown(props.name);
        const input = migrationsInput(yield* resolveKnown(props.migrations));
        if (name === UNRESOLVED || input.kind !== "dir") {
          continue;
        }
        // Refused, naming the database, by its own check.
        const migrations = yield* readMigrations(input).pipe(Effect.option);
        if (migrations._tag === "None" || migrations.value.files.length === 0) {
          continue;
        }
        // An unpinned name is generated for its resource alone.
        const identity = typeof name === "string" ? name : `\0${resource.FQN}`;
        const label = typeof name === "string" ? name : resource.LogicalId;
        const key = migrationsKey(migrations.value);
        const other = given.get(identity);
        if (other !== undefined && other.key !== key && other.fqn === fqn) {
          return twoResourcesRefusal(fqn, label);
        }
        if (other !== undefined && other.key !== key) {
          return `${componentLabel(component)}: Workers ${other.fqn} and ${fqn} give D1 database ${label} different migrations (their files, contents or \`migrations.table\`), and a database has one schema history; bind one Database resource from both, or give both the same migrations`;
        }
        given.set(identity, { fqn, key });
      }
    }
  }
  return undefined;
});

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
 * instance-type memory against its own limit, so an explicit memory (a
 * component member's `organism.memoryMb`) must hold the largest instance
 * type plus celld itself, as organismd checks at Commit. An App on an
 * automatic share is checked by organismd alone, since only it knows the
 * share.
 */
const containerMemoryRefusal = Effect.fn(function* (stack: Declared) {
  const apps: Array<{ label: string; memoryMb: unknown; workers: string[] }> = [];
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
      memoryMb,
      workers: component.workers,
    });
  }
  for (const { label, memoryMb, workers } of apps) {
    if (typeof memoryMb !== "number") {
      continue;
    }
    for (const { resource: container } of workers.flatMap((fqn) => containersOf(stack, fqn))) {
      const instanceType = yield* resolveKnown(propsOf(container).instanceType);
      if (instanceType === UNRESOLVED) {
        continue;
      }
      const needed = neededMemoryMb(instanceType as string | undefined);
      if (needed !== undefined && memoryMb < needed) {
        return `${label}: its Node has ${memoryMb} MB of memory (\`organism.memoryMb\`), but Container ${container.LogicalId}'s instance type ${String(instanceType ?? "lite")} needs ${needed} MB: the instance type's memory plus ${NODE_HEADROOM_MB} MB for celld itself; raise \`organism.memoryMb\` or pick a smaller \`instanceType\``;
      }
    }
  }
  return undefined;
});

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
  return tagsPropsRefusal(options as OrganismWorkerOptions, props);
};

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
  // A component no root reaches isn't deployed, so neither its App's
  // settings nor its Workers' exposure apply.
  const undeployed = !componentOf(stack, fqn).deploys;
  const notDeployed = (what: string) =>
    `${what} is supported only on a Worker whose App organism deploys, but service bindings join this one to Workers no root reaches; bind them from a Worker no other binds`;
  return (
    workerPropsRefusal(props as Cloudflare.WorkerProps) ??
    organismOptionsRefusal(props as Cloudflare.WorkerProps) ??
    (isSet(props.organism) && undeployed ? notDeployed("`organism`") : undefined) ??
    (isSet(props.domain) && undeployed ? notDeployed("`domain`") : undefined) ??
    (selfUrls.length > 0 && undeployed ? notDeployed(selfUrlLabel(selfUrls)) : undefined) ??
    selfUrlPropsRefusal(selfUrls, props as Cloudflare.WorkerProps) ??
    containerClassRefusal(stack, fqn) ??
    crossWorkerClassRefusal(stack, fqn) ??
    crossWorkerWorkflowSweep(stack, fqn) ??
    duplicateWorkflowRefusal(stack, fqn) ??
    serviceTargetRefusal(stack, fqn) ??
    (yield* containerImagesRefusal(stack, fqn, props)) ??
    refusalOf(rows, {
      script: typeof props.name === "string" ? props.name : undefined,
      previousClasses: [],
    }) ??
    envRefusal(workerEnv(props.env as Record<string, unknown> | undefined, rows, undefined))
  );
});

/**
 * Why an Organism can't deploy a Container or a data resource with these
 * props, naming it, or `undefined` when it can or the resource is neither.
 */
const resourceRefusal = (
  resource: Declared["resources"][string],
  props: Record<string, unknown>,
): string | undefined => {
  if (resource.Type === CONTAINER_TYPE) {
    return labelled(`Container ${resource.LogicalId}`, containerRefusal(props as ContainerProps));
  }
  if (resource.Type === WORKFLOW_TYPE) {
    return labelled(`Workflow ${resource.LogicalId}`, workflowPropsRefusal(props));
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

/**
 * Why celld can't apply a D1 database's migrations, naming it, or
 * `undefined` when it can or the resource is no database.
 */
const d1MigrationsRefusal = Effect.fn(function* (
  resource: Declared["resources"][string],
  props: Record<string, unknown>,
) {
  if (resource.Type !== Cloudflare.D1.Database.Type) {
    return undefined;
  }
  const refusal = yield* readMigrations(migrationsInput(props.migrations)).pipe(
    Effect.match({ onFailure: (refusal) => refusal, onSuccess: () => undefined }),
  );
  return labelled(`D1 database ${resource.LogicalId}`, refusal);
});

/**
 * The plan warning for a D1 database whose `migrations` no Worker of the
 * stack ships, since none binds it, or `undefined` when one does or it has
 * none.
 */
const unboundMigrationsWarning = (
  stack: Declared,
  resource: Declared["resources"][string],
  props: Record<string, unknown>,
) => {
  if (
    resource.Type !== Cloudflare.D1.Database.Type ||
    migrationsInput(props.migrations).kind === "none" ||
    Object.values(stack.resources).some(
      (worker) =>
        worker.Type === Cloudflare.Worker.Type &&
        databasesOf(stack, worker.FQN).some((bound) => bound.resource.FQN === resource.FQN),
    )
  ) {
    return undefined;
  }
  return `D1 database ${resource.LogicalId} has \`migrations\` but no Worker binds it, so nothing applies them; organismd applies a database's migrations when it Commits an App whose Worker binds the database`;
};

const unsupportedResource = (refusal: string) =>
  Effect.fail(new UnsupportedResourceError({ message: `Organism: ${refusal}` }));

/**
 * Fails on the first Organism resource in the stack that an Organism can't
 * deploy: a Worker's props or binding data, a service binding reaching no
 * Worker of the stack, a Queue Consumer, a routed component's Worker taking
 * the router's script name, two of a component's Workers hosting one
 * Durable Object class or disagreeing on an App-wide setting, a plan moving
 * a deployed Worker between Apps, a Container's props or an App too small
 * for its containers, or a data resource's props or pinned name. Values
 * waiting on another resource's output are skipped; the resource's own
 * checks see them once they are resolved. A stack it deploys gets a plan
 * warning (`warnings.ts`) for each Worker, Durable Object class and
 * Container setting props an Organism ignores, naming them.
 */
export const refuseUnsupported = Effect.fn(function* () {
  const stack = yield* Stack;
  const stackRefusal =
    (yield* consumersRefusal(stack)) ??
    routerNameRefusal(stack) ??
    workflowHostingRefusal(stack) ??
    sharedClassRefusal(stack) ??
    (yield* appSettingsSweep(stack)) ??
    regroupingRefusal(stack, yield* recordedWorkersOf(stack)) ??
    (yield* containerMemoryRefusal(stack)) ??
    (yield* d1MigrationsSweep(stack));
  if (stackRefusal !== undefined) {
    return yield* unsupportedResource(stackRefusal);
  }
  const access = yield* accessDeclarations(stack);
  let gatedWorker: string | undefined;
  for (const resource of Object.values(stack.resources)) {
    if (resource.Type !== Cloudflare.Worker.Type) continue;
    const input = propsOf(resource).access;
    if (input === undefined) continue;
    yield* declaredWorkerAccess(resource.FQN, input, access);
    gatedWorker ??= resource.FQN;
  }
  if (gatedWorker !== undefined) {
    for (const resource of Object.values(stack.resources)) {
      if (resource.Type !== Cloudflare.Worker.Type) continue;
      const assets = yield* resolveKnown(propsOf(resource).assets);
      const refusal = accessAssetOrderRefusal(stack, resource.FQN, assets);
      if (refusal !== undefined) {
        return yield* new UnsupportedWorkerError({
          message: `Organism: Worker ${resource.FQN}: ${refusal}`,
        });
      }
    }
  }
  for (const resource of Object.values(stack.resources)) {
    if (
      resource.Type === Cloudflare.Access.Application.Type &&
      !isWorkerAccessEnrollment(stack, resource.FQN)
    ) {
      return yield* unsupportedResource(
        `Access Application ${resource.FQN}: only dedicated Worker enrollments are supported`,
      );
    }
  }
  // Validate standalone declarations too, including a Group cycle not yet
  // referenced by a Worker.
  for (const { resource, kind, id } of access.declarations) {
    yield* compileAccess(
      resource.FQN,
      {
        policies: kind === "policy" ? [id] : [{ decision: "allow", include: [{ group: id }] }],
      },
      access.local,
    ).pipe(
      Effect.mapError(
        (error) =>
          new UnsupportedResourceError({
            message: `Access ${kind} ${resource.FQN}: ${error.message}`,
          }),
      ),
    );
  }
  const warnings: (string | undefined)[] = [];
  for (const resource of Object.values(stack.resources)) {
    const props = (yield* resolveKnown(resource.Props ?? {})) as Record<string, unknown>;
    if (resource.Type === Cloudflare.Worker.Type) {
      const refusal = yield* workerRefusal(stack, resource.FQN, props);
      if (refusal !== undefined) {
        return yield* new UnsupportedWorkerError({
          message: `Organism: Worker ${resource.FQN}: ${refusal}`,
        });
      }
      const rows = (yield* resolveKnown(stack.bindings[resource.FQN] ?? [])) as BindingRow[];
      warnings.push(...workerWarnings(resource.FQN, props, rows));
      continue;
    }
    const refusal =
      resourceRefusal(resource, props) ?? (yield* d1MigrationsRefusal(resource, props));
    if (refusal !== undefined) {
      return yield* unsupportedResource(refusal);
    }
    warnings.push(unboundMigrationsWarning(stack, resource, props));
    if (resource.Type === CONTAINER_TYPE) {
      warnings.push(
        ignoredPropsWarning(
          `Container ${resource.LogicalId}`,
          cloudflareOnlyProps(props as ContainerProps),
        ),
      );
    }
  }
  warnings.push(...(yield* workflowRemovalWarnings(stack)));
  warnings.push(...(yield* backfillWarnings(stack)));
  // A stack an Organism refuses gets its refusal alone.
  for (const warning of warnings) {
    if (warning !== undefined) {
      yield* planWarning(warning);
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
