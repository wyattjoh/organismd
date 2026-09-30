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
import * as Redacted from "effect/Redacted";
import { type BindingRow, refusalOf, UNRESOLVED } from "./bindings.ts";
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
  "assets",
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
const resolveKnown = (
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
  // Plain strings deploy as celld `vars`, which is also how the stock layers
  // hand a Worker its resources' names. Secrets and structured values wait
  // for the Entry wrapper.
  for (const [key, value] of Object.entries((props.env as Record<string, unknown>) ?? {})) {
    if (value === UNRESOLVED || typeof value === "string") {
      continue;
    }
    return Redacted.isRedacted(value)
      ? `\`env\` value ${key} is a secret, which an Organism does not support yet`
      : `\`env\` value ${key} is not a string; an Organism supports only string \`env\` values yet`;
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
 * @param value - A declared value, such as a Consumer's `scriptName` or a
 *   service binding's `service`.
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
 * The service bindings a Worker's declared binding data records, each with
 * the FQN of the Worker it reaches, if any.
 *
 * @param stack - The stack's declared resources and binding data.
 * @param fqn - The binding Worker's FQN.
 * @returns One entry per service binding, by binding name.
 */
export const servicesOf = (stack: Declared, fqn: string) =>
  ((stack.bindings[fqn] ?? []) as BindingRow[])
    .flatMap((row) => (row.data?.bindings as Record<string, unknown>[] | undefined) ?? [])
    .filter((item) => item.type === "service")
    .map((item) => ({ name: String(item.name), target: workerNamedBy(stack, item.service) }));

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
 * can: each must name a Worker of the stack, and no two may consume one
 * queue, because celld delivers a queue to one consumer.
 */
const consumersRefusal = Effect.fn(function* (stack: Declared) {
  const consumed = new Map<string, string>();
  for (const resource of Object.values(stack.resources)) {
    if (resource.Type !== Cloudflare.Queues.Consumer.Type) {
      continue;
    }
    const declared = propsOf(resource);
    if (workerNamedBy(stack, declared.scriptName) === undefined) {
      return `Queue Consumer ${resource.FQN}: \`scriptName\` must be the \`workerName\` of a Worker in this stack`;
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
 * Why a stack's Co-hosted Workers can't be deployed, or `undefined` when
 * they can: a Worker that runs only as a Co-hosted Worker can't have crons,
 * because celld fires only the Primary Worker's.
 */
const cohostedRefusal = Effect.fn(function* (stack: Declared) {
  const primaries = new Set(
    Object.values(stack.resources)
      .filter((resource) => resource.Type === "Organism.App")
      .map((resource) => (propsOf(resource).worker as { FQN?: string } | undefined)?.FQN)
      .filter((fqn) => fqn !== undefined),
  );
  const boundBy = new Map<string, string>();
  const pending = [...primaries];
  for (let binder = pending.pop(); binder !== undefined; binder = pending.pop()) {
    for (const { target } of servicesOf(stack, binder)) {
      if (target !== undefined && !primaries.has(target) && !boundBy.has(target)) {
        boundBy.set(target, binder);
        pending.push(target);
      }
    }
  }
  for (const [fqn, binder] of boundBy) {
    const worker = stack.resources[fqn];
    const crons = (yield* resolveKnown(propsOf(worker ?? {}).crons)) as unknown;
    const rows = (yield* resolveKnown(stack.bindings[fqn] ?? [])) as BindingRow[];
    const hasCrons =
      (Array.isArray(crons) && crons.length > 0) || rows.some((row) => isSet(row.data?.crons));
    if (hasCrons) {
      return `Worker ${fqn} has crons but runs only as a Co-hosted Worker (bound as a service by ${binder}), and only a Primary Worker's crons fire; declare them on the Primary Worker`;
    }
  }
  return undefined;
});

/**
 * Fails on the first Organism resource in the stack that an Organism can't
 * deploy: a Worker's props or binding data, a Co-hosted Worker's crons, a
 * Queue Consumer, or a data resource's props or pinned name. Values waiting
 * on another resource's output are skipped; the resource's own checks see
 * them once they are resolved.
 */
export const refuseUnsupported = Effect.fn(function* () {
  const stack = yield* Stack;
  const cohosted = yield* cohostedRefusal(stack);
  if (cohosted !== undefined) {
    return yield* new UnsupportedWorkerError({ message: `Organism: ${cohosted}` });
  }
  const consumers = yield* consumersRefusal(stack);
  if (consumers !== undefined) {
    return yield* new UnsupportedResourceError({ message: `Organism: ${consumers}` });
  }
  for (const resource of Object.values(stack.resources)) {
    const props = (yield* resolveKnown(resource.Props ?? {})) as Record<string, unknown>;
    if (resource.Type === Cloudflare.Worker.Type) {
      const rows = (yield* resolveKnown(stack.bindings[resource.FQN] ?? [])) as BindingRow[];
      const loose = servicesOf(stack, resource.FQN).find(({ target }) => target === undefined);
      const refusal =
        workerPropsRefusal(props as Cloudflare.WorkerProps) ??
        refusalOf(rows, {
          script: typeof props.name === "string" ? props.name : undefined,
          previousClasses: [],
        }) ??
        (loose === undefined
          ? undefined
          : `service binding ${loose.name} must reach a Worker in this stack`);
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
