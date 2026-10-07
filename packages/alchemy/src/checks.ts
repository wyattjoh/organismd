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
import { isPlainData } from "alchemy/Util/data";
import * as Data from "effect/Data";
import * as Effect from "effect/Effect";
import * as Exit from "effect/Exit";
import type * as rolldown from "rolldown";
import { readSiteAssets } from "./assets.ts";
import { type BindingRow, refusalOf, UNRESOLVED } from "./bindings.ts";
import type { Client } from "./client.ts";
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
import { isScriptName } from "./name.ts";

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
  "vite",
  "source",
  "namespace",
  "version",
  "preview",
  "domain",
  "routes",
  "access",
  "tailConsumers",
  "streamingTailConsumers",
  "rules",
] as const satisfies (keyof Cloudflare.WorkerProps)[];

const isEmpty = (value: unknown) =>
  (Array.isArray(value) && value.length === 0) ||
  (typeof value === "object" && value !== null && Object.keys(value).length === 0);

const isSet = (value: unknown) =>
  value !== UNRESOLVED && value !== undefined && value !== null && !isEmpty(value);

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
  if ((props.main as unknown) !== UNRESOLVED) {
    if (typeof props.main !== "string") {
      return "`main` is required";
    }
    if (props.main.endsWith(".py")) {
      return "Python Workers are not supported";
    }
  }
  const assets = assetsRefusal(props.assets);
  if (assets !== undefined) {
    return assets;
  }
  // Besides its Durable Object classes, an Effect-native Worker exports its
  // own handlers as `default`.
  const workflow = Object.entries(props.exports ?? {}).find(([, value]) =>
    Cloudflare.isWorkflowExport(value),
  );
  if (workflow !== undefined) {
    return `Workflow ${workflow[0]} is not supported`;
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
 * The FQN of the Worker in the stack that `value` names: a Worker's
 * `workerName` output (or an expression over it), or a literal naming a
 * Worker whose `name` prop pins it.
 *
 * @param stack - The stack's declared resources.
 * @param value - A declared value, such as a Consumer's `scriptName`.
 * @returns The Worker's FQN, or `undefined` when it names no Worker here.
 */
export const workerNamedBy = (stack: Declared, value: unknown): string | undefined => {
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
      .filter((resource) => resource.Type === "Organism.App")
      .map((resource) => (propsOf(resource).worker as { FQN?: string } | undefined)?.FQN)
      .filter((fqn) => fqn !== undefined),
  );

/**
 * Why a stack's Queue Consumers can't be deployed, or `undefined` when they
 * can: each must name a Worker the stack's Apps serve as their Primary
 * Worker, because only a Primary Worker is deployed and its Artifact carries
 * the consumer, and no two may consume one queue, because celld delivers a
 * queue to one consumer.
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
    if (!primaries.has(worker)) {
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
  for (const row of (stack.bindings[fqn] ?? []) as BindingRow[]) {
    const items = (row.data?.containers as { className?: unknown; hash?: unknown }[]) ?? [];
    for (const { className, hash } of items) {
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
 * Why an App's Nodes can't run its Primary Worker's containers, or
 * `undefined` when they can or its memory isn't set: a Node counts each
 * running container's instance-type memory against its own limit, so an
 * explicit `memoryMb` must hold the largest instance type plus celld itself,
 * as organismd checks at Commit. An App on an automatic share is checked by
 * organismd alone, since only it knows the share.
 */
const containerMemoryRefusal = Effect.fn(function* (stack: Declared) {
  for (const app of Object.values(stack.resources)) {
    if (app.Type !== "Organism.App") {
      continue;
    }
    const worker = (propsOf(app).worker as { FQN?: string } | undefined)?.FQN;
    const memoryMb = yield* resolveKnown(propsOf(app).memoryMb);
    if (worker === undefined || typeof memoryMb !== "number") {
      continue;
    }
    for (const { resource: container } of containersOf(stack, worker)) {
      const instanceType = yield* resolveKnown(propsOf(container).instanceType);
      if (instanceType === UNRESOLVED) {
        continue;
      }
      const needed = neededMemoryMb(instanceType as string | undefined);
      if (needed !== undefined && memoryMb < needed) {
        return `App ${app.FQN}: its Nodes have ${memoryMb} MB of memory each, but Container ${container.LogicalId}'s instance type ${String(instanceType ?? "lite")} needs ${needed} MB: the instance type's memory plus ${NODE_HEADROOM_MB} MB for celld itself; raise \`memoryMb\` or pick a smaller \`instanceType\``;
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
 * Why organismd would refuse an App's props, or `undefined` when it
 * wouldn't: each of its service's `tailscale.tags` must be a `tag:name`, and
 * a list must name at least one.
 */
export const appPropsRefusal = (props: Record<string, unknown>): string | undefined => {
  const tailscale = props.tailscale;
  const tags =
    typeof tailscale === "object" && tailscale !== null
      ? (tailscale as { tags?: unknown }).tags
      : undefined;
  if (tags === undefined || tags === UNRESOLVED) {
    return undefined;
  }
  if (!Array.isArray(tags)) {
    return "`tailscale.tags` must be a list of tags";
  }
  if (tags.length === 0) {
    return "`tailscale.tags` must name at least one tag";
  }
  const bad = tags.find((tag) => tag !== UNRESOLVED && (typeof tag !== "string" || !TAG.test(tag)));
  return bad === undefined
    ? undefined
    : `\`tailscale.tags\`: ${JSON.stringify(bad)} is not a tag; use the form tag:name`;
};

/**
 * Whether an App declares no Hosts, which organismd allows only on an
 * Organism with Tailscale, where the App's service name routes to it.
 */
const hostless = (props: Record<string, unknown>) =>
  props.hosts === undefined || (Array.isArray(props.hosts) && props.hosts.length === 0);

/**
 * Why organismd would refuse an App's `hosts` on an Organism that does or
 * doesn't run a tailnet node, or `undefined` when it wouldn't: without
 * Tailscale an App must declare at least one Host.
 */
export const appHostsRefusal = (
  props: Record<string, unknown>,
  tailscale: boolean,
): string | undefined =>
  hostless(props) && !tailscale
    ? "`hosts` must name at least one Host on an Organism without Tailscale"
    : undefined;

/**
 * What the sweep asks organismd: whether it runs a tailnet node.
 */
export type Organism = Pick<Client, "tailscaleEnabled">;

/**
 * Fails on the first Organism resource in the stack that an Organism can't
 * deploy: a Worker's props or binding data, a Queue Consumer, a Container's
 * props or an App too small for its containers, an App's service tags or
 * missing Hosts, or a data resource's props or pinned name. Values waiting
 * on another resource's output are skipped; the resource's own checks see
 * them once they are resolved. `organism` is asked whether it runs a tailnet
 * node only when some App declares no Hosts.
 */
export const refuseUnsupported = Effect.fn(function* (organism: Organism) {
  const stack = yield* Stack;
  let tailscale: boolean | undefined;
  const consumers = yield* consumersRefusal(stack);
  if (consumers !== undefined) {
    return yield* new UnsupportedResourceError({ message: `Organism: ${consumers}` });
  }
  const memory = yield* containerMemoryRefusal(stack);
  if (memory !== undefined) {
    return yield* new UnsupportedResourceError({ message: `Organism: ${memory}` });
  }
  for (const resource of Object.values(stack.resources)) {
    const props = (yield* resolveKnown(resource.Props ?? {})) as Record<string, unknown>;
    if (resource.Type === "Organism.App") {
      if (hostless(props)) {
        tailscale ??= yield* organism.tailscaleEnabled();
      }
      const refusal = appPropsRefusal(props) ?? appHostsRefusal(props, tailscale ?? true);
      if (refusal !== undefined) {
        return yield* new UnsupportedResourceError({
          message: `Organism: App ${resource.FQN}: ${refusal}`,
        });
      }
      continue;
    }
    if (resource.Type === CONTAINER_TYPE) {
      const refusal = containerRefusal(props as ContainerProps);
      if (refusal !== undefined) {
        return yield* new UnsupportedResourceError({
          message: `Organism: Container ${resource.LogicalId}: ${refusal}`,
        });
      }
      continue;
    }
    if (resource.Type === Cloudflare.Worker.Type) {
      const rows = (yield* resolveKnown(stack.bindings[resource.FQN] ?? [])) as BindingRow[];
      const refusal =
        workerPropsRefusal(props as Cloudflare.WorkerProps) ??
        containerClassRefusal(stack, resource.FQN) ??
        (yield* containerImagesRefusal(stack, resource.FQN, props)) ??
        refusalOf(rows, {
          script: typeof props.name === "string" ? props.name : undefined,
          previousClasses: [],
        }) ??
        envRefusal(workerEnv(props.env as Record<string, unknown> | undefined, rows));
      if (refusal !== undefined) {
        return yield* new UnsupportedWorkerError({
          message: `Organism: Worker ${resource.FQN}: ${refusal}`,
        });
      }
      continue;
    }
    const check = DATA_CHECKS[resource.Type];
    if (check === undefined) {
      continue;
    }
    const pinned = check.pinned(props);
    const refusal = dataRefusal(check, props, typeof pinned === "string" ? pinned : undefined);
    if (refusal !== undefined) {
      return yield* new UnsupportedResourceError({
        message: `Organism: ${check.kind} ${resource.LogicalId}: ${refusal}`,
      });
    }
  }
});
