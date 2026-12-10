// A Worker's binding data, as the stock Cloudflare binding layers record it
// through `worker.bind`, its Queue Consumers, and its string `env` values,
// translated into celld's `wrangler.json` shapes. What celld can't run is
// refused by name before anything is written.
import { createHash } from "node:crypto";
import type * as Cloudflare from "@alchemy.run/cloudflare";
import { isResolved } from "alchemy/Diff";
import { decodeSettings } from "./containers.ts";
import { RESERVED_PREFIX, SCHEDULED_ENTRYPOINT, WORKFLOW_ALIAS_PREFIX } from "./runtime.ts";

/**
 * One contribution to a Worker's binding data, as `worker.bind` records it.
 */
export type BindingRow = { sid: string; data: Record<string, unknown> | undefined };

/**
 * Stands in for a value that depends on another resource's output that
 * isn't known yet, so the checks skip it.
 */
export const UNRESOLVED: unique symbol = Symbol("organism.unresolved");

/**
 * Whether a binding value is known: neither {@link UNRESOLVED} nor an
 * Alchemy output still waiting on its upstream.
 */
const known = (value: unknown) => value !== UNRESOLVED && isResolved(value);

/**
 * One binding in a row's `bindings`, in Alchemy's metadata shape.
 */
export type Item = Record<string, unknown> & { type: string; name: string };

/**
 * Binding data that only tunes Cloudflare features an Organism doesn't have,
 * so it has no effect here.
 */
const IGNORED_DATA = new Set(["cache", "observability"]);

/**
 * The binding types that name a data resource (KV, D1, R2, and a Queue
 * producer), which an Organism deploys alongside Durable Object namespaces.
 */
const DATA_BINDING_TYPES: ReadonlySet<string> = new Set([
  "kv_namespace",
  "d1",
  "r2_bucket",
  "queue",
]);

/**
 * The binding types of env values, which `env.ts` deploys as vars and
 * Brokered secrets.
 */
export const ENV_BINDING_TYPES: ReadonlySet<string> = new Set([
  "plain_text",
  "secret_text",
  "json",
]);

/**
 * Keys Alchemy adds to a binding for its own use, which celld never sees.
 */
const ALCHEMY_ONLY_KEYS = new Set(["queueId", "shim"]);

/**
 * Whether `value` is absent: `undefined`, `null`, or an empty list or object.
 *
 * @param value - Any declared value.
 * @returns `true` when it holds nothing.
 */
export const isEmpty = (value: unknown) =>
  value === undefined ||
  value === null ||
  (Array.isArray(value) && value.length === 0) ||
  (typeof value === "object" && Object.keys(value).length === 0);

/**
 * Whether a declared value is set: known (not {@link UNRESOLVED}) and not
 * {@link isEmpty}.
 *
 * @param value - Any declared value.
 * @returns `true` when it is known and holds something.
 */
export const isSet = (value: unknown) => value !== UNRESOLVED && !isEmpty(value);

/**
 * Whether a declared Cloudflare-only setting is set to something a plan warns
 * an Organism ignores: {@link isSet} and not `false`, which turns off a
 * feature an Organism doesn't have anyway.
 *
 * @param value - Any declared value.
 */
export const isIgnoredSet = (value: unknown) => isSet(value) && value !== false;

/**
 * The longest name celld accepts for a binding or var.
 */
export const MAX_BINDING_NAME = 128;

/**
 * celld's rule for a binding name: a JavaScript identifier of at most
 * {@link MAX_BINDING_NAME} characters.
 */
const isBindingName = (name: string) =>
  name.length <= MAX_BINDING_NAME && /^[A-Za-z_$][A-Za-z0-9_$]*$/.test(name);

/**
 * Why celld can't take `name` for a binding of `type`, or `undefined` when
 * it can. celld checks every binding name but a Durable Object's, which it
 * resolves by string key, so Domain's dotted `<Model>.<View>` names deploy;
 * a Workflow binding celld would refuse deploys under a reserved alias
 * ({@link workflowBindingName}), so Domain's `<Model>.DomainBackfill`
 * deploys too. Either still needs a name outside organism's reserved prefix.
 */
const bindingNameRefusal = (type: string, name: string) => {
  if (type !== "durable_object_namespace" && type !== "workflow") {
    return isBindingName(name)
      ? undefined
      : `binding name ${JSON.stringify(name)} is not one celld accepts; use a JavaScript identifier of at most ${MAX_BINDING_NAME} characters`;
  }
  if (name === "") {
    return `binding name "" is empty; name the ${type === "workflow" ? "Workflow" : "Durable Object"} binding`;
  }
  return name.startsWith(RESERVED_PREFIX)
    ? `binding name ${JSON.stringify(name)} starts with ${RESERVED_PREFIX}, which organism reserves for its own bindings`
    : undefined;
};

/**
 * The name celld deploys the Workflow binding `name` under: `name` itself
 * when celld accepts it, else {@link WORKFLOW_ALIAS_PREFIX} and a short hash
 * of it, the same every time, which the Entry wrapper's env view answers
 * under `name` ({@link bindingAliases}).
 *
 * @param name - The binding's own name.
 * @returns The name celld deploys it under.
 */
export const workflowBindingName = (name: string) =>
  isBindingName(name)
    ? name
    : `${WORKFLOW_ALIAS_PREFIX}${createHash("sha256").update(name).digest("hex").slice(0, 16)}`;

/**
 * The refusal for a Workflow binding `name` whose class `className` is
 * hosted by the Worker `host`, naming the workaround. celld runs a Workflow
 * only in the Worker that declares it.
 *
 * @param name - The binding's name.
 * @param className - The bound `WorkflowEntrypoint` class.
 * @param host - The Worker hosting the class, as the message names it.
 * @returns The refusal.
 */
export const crossWorkerWorkflowRefusal = (name: string, className: string, host: string) =>
  `Workflow binding ${name} reaches Workflow class ${className} on another Worker (${host}), which an Organism does not support; celld runs a Workflow only in the Worker that declares it, so expose RPC methods on ${host} that use it and call them through \`bindWorker\``;

/**
 * One container-backed class in a row's `containers`, as Alchemy's
 * Container binding records it: the class, and the bound Container's
 * `hash.image`, which carries its settings.
 */
type ContainerItem = { className: unknown; hash: unknown };

/**
 * Every container-backed class the Worker's binding data records, each with
 * the `sid` of the row that recorded it.
 *
 * @param rows - The Worker's binding data.
 * @returns The classes, in row order, duplicates included.
 */
export const containerItemsOf = (rows: readonly BindingRow[]) =>
  rows.flatMap((row) =>
    ((row.data?.containers as ContainerItem[] | undefined) ?? []).map((container) => ({
      sid: row.sid,
      ...container,
    })),
  );

/**
 * The container-backed classes whose Container's settings aren't known yet:
 * its precreate ran while its image, type or cap waited on another resource.
 * Alchemy reconciles the Worker again once they are known.
 *
 * @param rows - The Worker's resolved binding data.
 * @returns The class names, sorted.
 */
export const pendingContainers = (rows: readonly BindingRow[]) =>
  [
    ...new Set(
      containerItemsOf(rows)
        .filter((container) => container.hash === undefined)
        .map((container) => String(container.className)),
    ),
  ].sort();

/**
 * Every binding the Worker's binding data records, in row order.
 *
 * @param rows - The Worker's binding data.
 * @returns The bindings, duplicates included.
 */
export const itemsOf = (rows: readonly BindingRow[]) =>
  rows.flatMap((row) => (row.data?.bindings as Item[] | undefined) ?? []);

/**
 * Whether a Durable Object binding reaches a class this Worker hosts. A
 * `scriptName` that isn't known yet counts as this Worker; the stack sweep
 * (`checks.ts`) refuses one naming another Worker of the stack before it
 * resolves.
 */
const isHosted = (item: Item, script: string | undefined) =>
  item.scriptName === undefined ||
  !known(item.scriptName) ||
  script === undefined ||
  item.scriptName === script;

/**
 * The refusal for a Durable Object binding `name` that reaches class
 * `className` on the Worker `host`, naming the workaround. celld drops a
 * binding's `script_name` and keys its objects by the binding Worker, so it
 * can't reach another Worker's objects.
 *
 * @param name - The binding's name.
 * @param className - The bound class.
 * @param host - The Worker hosting the class, as the message names it.
 * @returns The refusal.
 */
export const crossWorkerRefusal = (name: string, className: string, host: string) =>
  `Durable Object binding ${name} reaches class ${className} on another Worker (${host}), which an Organism does not support; expose RPC methods on ${host} that use it and call them through \`bindWorker\``;

/**
 * The Durable Object classes a Worker hosts, sorted.
 *
 * @param rows - The Worker's binding data.
 * @param script - The Worker's script name, when known.
 * @returns The class names of every Durable Object binding to this Worker.
 */
export const hostedClasses = (rows: readonly BindingRow[], script: string | undefined) =>
  [...new Set(hostedItems(rows, script).map(({ className }) => className))].sort();

/**
 * The Durable Object bindings to classes the Worker hosts, each with its
 * class.
 */
const hostedItems = (rows: readonly BindingRow[], script: string | undefined) =>
  itemsOf(rows)
    .filter((item) => item.type === "durable_object_namespace" && isHosted(item, script))
    .map((item) => ({ item, className: String(item.className ?? item.name) }));

/**
 * The `WorkflowEntrypoint` classes a Worker's Workflow bindings name, sorted.
 *
 * @param rows - The Worker's binding data.
 * @returns The class names.
 */
export const workflowClasses = (rows: readonly BindingRow[]) =>
  [
    ...new Set(
      itemsOf(rows)
        .filter((item) => item.type === "workflow")
        .map((item) => String(item.className ?? item.name)),
    ),
  ].sort();

/**
 * Why an Organism can't deploy the Worker's binding data, or `undefined` when
 * it can. Values that aren't resolved yet, such as the ids of resources a
 * plan creates, are skipped; everything else is checked.
 *
 * @param rows - The Worker's binding data.
 * @param options - `script` is the Worker's script name, when known;
 *   `previousClasses` are the Durable Object classes it hosted before, and
 *   `previousBindings` the class each of its Durable Object bindings held
 *   then, when it recorded them, and `retiredClasses` those it had retired.
 * @returns The first refusal, naming the binding or class.
 */
export const refusalOf = (
  rows: readonly BindingRow[],
  options: {
    script: string | undefined;
    previousClasses: readonly string[];
    previousBindings?: Readonly<Record<string, string>> | undefined;
    retiredClasses?: readonly string[] | undefined;
  },
): string | undefined => {
  for (const { sid, data } of rows) {
    for (const [key, value] of Object.entries(data ?? {})) {
      if (
        value === UNRESOLVED ||
        isEmpty(value) ||
        IGNORED_DATA.has(key) ||
        key === "crons" ||
        key === "bindings" ||
        // Env values the Entry wrapper delivers (see `env.ts`).
        key === "env"
      ) {
        continue;
      }
      if (key === "containers") {
        continue;
      }
      if (key === "retiringClasses" && Array.isArray(value)) {
        // Domain's old classes (beta.88's one class per model): a deploy
        // moves their objects out, which needs Cloudflare's Workflows and
        // listing APIs. One the Worker doesn't host is left out, as on
        // Cloudflare; one it hosts would lose its objects.
        const hosted = value
          .map((item) => (item as { className?: unknown } | null)?.className)
          .find(
            (className): className is string =>
              typeof className === "string" && options.previousClasses.includes(className),
          );
        if (hosted !== undefined) {
          return `Durable Object class ${hosted} retires by moving its objects into another class (from ${JSON.stringify(sid)}), which an Organism can't run yet`;
        }
        continue;
      }
      return `binding data \`${key}\` is not supported yet (from ${JSON.stringify(sid)})`;
    }
  }

  const seen = new Map<string, string>();
  for (const item of itemsOf(rows)) {
    const { type, name } = item;
    // A service binding reaches another member of this Worker's App, which
    // the App Commits beside this one; the stack sweep (`checks.ts`) checks it is one.
    if (type === "service") {
      if (isSet(item.props)) {
        return `service binding ${name} passes \`props\` to its entrypoint, which celld does not deliver`;
      }
      const entrypoint = item.entrypoint;
      if (known(entrypoint) && entrypoint !== undefined && typeof entrypoint !== "string") {
        return `service binding ${name}'s \`entrypoint\` must be the name of a class the Worker exports`;
      }
      if (entrypoint === SCHEDULED_ENTRYPOINT) {
        return `service binding ${name} reaches the entrypoint ${SCHEDULED_ENTRYPOINT}, which organism reserves for the App's router to fire crons through`;
      }
    }
    if (
      type !== "service" &&
      type !== "worker_loader" &&
      // `Worker.URL`, lowered into a plain var holding the Worker's own URL
      // (`url.ts`).
      type !== "self_url" &&
      !DATA_BINDING_TYPES.has(type) &&
      !ENV_BINDING_TYPES.has(type) &&
      type !== "durable_object_namespace" &&
      type !== "workflow"
    ) {
      return `binding ${name} has type \`${type}\`, which an Organism does not support`;
    }
    const nameRefusal = bindingNameRefusal(type, name);
    if (nameRefusal !== undefined) {
      return nameRefusal;
    }
    if (type === "r2_bucket") {
      const jurisdiction = item.jurisdiction;
      if (known(jurisdiction) && jurisdiction !== undefined && jurisdiction !== "default") {
        return `R2 binding ${name} sets jurisdiction ${JSON.stringify(jurisdiction)}, which celld does not have`;
      }
    }
    // A Workflow runs in the Worker that declares it: Alchemy records no
    // `scriptName` for one this Worker hosts.
    if (
      type === "workflow" &&
      known(item.scriptName) &&
      item.scriptName !== undefined &&
      options.script !== undefined &&
      item.scriptName !== options.script
    ) {
      return crossWorkerWorkflowRefusal(
        name,
        String(item.className ?? name),
        String(item.scriptName),
      );
    }
    if (type === "durable_object_namespace") {
      const className = String(item.className ?? name);
      if (item.transferredFrom !== UNRESOLVED && !isEmpty(item.transferredFrom)) {
        return `Durable Object class ${className} is transferred from another Worker, which an Organism does not support`;
      }
      if (!isHosted(item, options.script)) {
        return crossWorkerRefusal(name, className, String(item.scriptName));
      }
    }
    // Stock layers bind the same resource from several places; identical
    // entries collapse, but one name can't mean two things.
    const key = JSON.stringify(celldEntry(item));
    const previous = seen.get(name);
    if (previous !== undefined && Object.values(item).every(known) && previous !== key) {
      return `binding name ${name} is bound twice to different resources`;
    }
    seen.set(name, key);
  }

  const current = new Set(hostedClasses(rows, options.script));
  const settingsByClass = new Map<string, { sid: string; hash: unknown }>();
  for (const { sid, className, hash } of containerItemsOf(rows)) {
    if (!known(className)) {
      continue;
    }
    if (!current.has(String(className))) {
      return `Container class ${String(className)} is not a Durable Object class this Worker hosts; bind the class to this Worker`;
    }
    // A precreated Container whose settings wait on another resource has no
    // hash yet; the Worker stages nothing until it does.
    if (!known(hash) || hash === undefined) {
      continue;
    }
    if (decodeSettings(hash) === undefined) {
      return `Container class ${String(className)}'s Container has no settings from the Organism provider; declare it with \`Cloudflare.Container\` in a stack using \`Organism.providers()\``;
    }
    const other = settingsByClass.get(String(className));
    if (other !== undefined && other.hash !== hash) {
      return `Container class ${String(className)} is declared by two Containers with different settings (${JSON.stringify(other.sid)} and ${JSON.stringify(sid)}); celld runs one container per class, so bind one Container to it`;
    }
    settingsByClass.set(String(className), { sid, hash });
  }
  // A class left out is retired, its objects kept (`retiredClasses`), but
  // celld can't carry them over to a class that takes its place, as Alchemy
  // reads `renamedFrom` or a new `className` under the same binding.
  // A class retired earlier keeps its objects too, so taking it over is a
  // rename, and hosting it again is not.
  const before = new Set([...options.previousClasses, ...(options.retiredClasses ?? [])]);
  const removed = new Set([...before].filter((className) => !current.has(className)));
  for (const { item, className } of hostedItems(rows, options.script)) {
    const from = [item.renamedFrom, heldBy(item.name, removed, options.previousBindings)].find(
      (name): name is string => typeof name === "string" && removed.has(name),
    );
    if (from !== undefined && from !== className && !before.has(className)) {
      return `Durable Object class ${from} would be renamed to ${className}, which an Organism does not support; keep the class's name, or bind ${className} as a new class beside it`;
    }
  }
  return undefined;
};

/**
 * The class the binding `name` held as the Worker last deployed. State
 * recorded before `classBindings` has no such map, so a binding is taken to
 * have held a removed class of its own name; a new `className` under a
 * binding named otherwise passes once, as a retirement beside a new class,
 * and the deploy records the map from then on.
 */
const heldBy = (
  name: string,
  removed: ReadonlySet<string>,
  previousBindings: Readonly<Record<string, string>> | undefined,
) => {
  if (previousBindings !== undefined) {
    return previousBindings[name];
  }
  return removed.has(name) ? name : undefined;
};

/**
 * The Durable Object classes a Worker has retired: those it hosted before or
 * had retired, and hosts no longer. celld leaves their objects in the App's
 * Prefix, so hosting one again under the same script serves them again.
 *
 * @param previous - The classes the Worker hosted before.
 * @param retired - The classes it had retired before.
 * @param current - The classes it hosts now.
 * @returns The retired classes, sorted.
 */
export const retiredClasses = (
  previous: readonly string[],
  retired: readonly string[],
  current: readonly string[],
) => [...new Set([...previous, ...retired])].filter((name) => !current.includes(name)).sort();

/**
 * The Durable Object binding names a Worker hosts, each with its class.
 *
 * @param rows - The Worker's binding data.
 * @param script - The Worker's script name.
 */
export const hostedBindings = (rows: readonly BindingRow[], script: string | undefined) =>
  Object.fromEntries(
    hostedItems(rows, script).map(({ item, className }) => [item.name, className]),
  );

/**
 * One binding in the shape celld's `wrangler.json` section for its type
 * takes, without the Alchemy-only keys.
 */
const celldEntry = (item: Item): Record<string, unknown> => {
  switch (item.type) {
    case "kv_namespace":
      return { binding: item.name, id: item.namespaceId };
    // celld identifies a D1 database by its name; an Organism's D1 ids are
    // their names.
    case "d1":
      return { binding: item.name, database_name: item.databaseId };
    case "r2_bucket":
      return { binding: item.name, bucket_name: item.bucketName };
    case "queue":
      return { binding: item.name, queue: item.queueName };
    case "durable_object_namespace":
      return { name: item.name, class_name: item.className ?? item.name };
    // `script_name` is the declaring Worker's, which `bindingConfig` adds.
    case "workflow":
      return {
        name: item.workflowName,
        binding: workflowBindingName(item.name),
        class_name: item.className ?? item.name,
      };
    case "service":
      return {
        binding: item.name,
        service: item.service,
        ...(item.entrypoint === undefined ? {} : { entrypoint: item.entrypoint }),
      };
    // A Dynamic Worker loader runs the code it loads in-process, in an
    // isolate of its own with no bindings but the ones the loader passes.
    case "worker_loader":
      return { binding: item.name };
    default:
      return Object.fromEntries(
        Object.entries(item).filter(([key]) => !ALCHEMY_ONLY_KEYS.has(key)),
      );
  }
};

/**
 * One Queue Consumer in celld's `queues.consumers` shape. celld counts the
 * batch timeout in whole seconds, so Alchemy's milliseconds round up.
 *
 * @param props - The Consumer resource's resolved props.
 * @returns The consumer entry, without the settings left unset.
 */
export const consumerEntry = (props: Cloudflare.Queues.ConsumerProps): Record<string, unknown> => {
  const settings = props.settings ?? {};
  const entry: Record<string, unknown> = {
    queue: props.queueId,
    max_batch_size: settings.batchSize,
    max_batch_timeout:
      settings.maxWaitTimeMs === undefined ? undefined : Math.ceil(settings.maxWaitTimeMs / 1000),
    max_retries: settings.maxRetries,
    max_concurrency: settings.maxConcurrency,
    retry_delay: settings.retryDelay,
    dead_letter_queue: props.deadLetterQueue,
  };
  return Object.fromEntries(Object.entries(entry).filter(([, value]) => value !== undefined));
};

/**
 * The Worker's containers in celld's `containers` shape, one per class,
 * sorted by class. Assumes {@link refusalOf} found nothing and every value
 * is resolved.
 */
const containerEntries = (rows: readonly BindingRow[]) => {
  const byClass = new Map<string, Record<string, unknown>>();
  for (const container of containerItemsOf(rows)) {
    const className = String(container.className);
    byClass.set(className, { class_name: className, ...decodeSettings(container.hash) });
  }
  return [...byClass.values()].sort((a, b) =>
    String(a.class_name).localeCompare(String(b.class_name)),
  );
};

/**
 * Each of the Worker's binding names celld can't take, mapped to the
 * reserved name it is deployed under: its dotted Workflow bindings. The
 * Entry wrapper's env view answers each under its own name.
 *
 * @param rows - The Worker's binding data.
 * @returns The aliases, sorted by name; empty when there are none.
 */
export const bindingAliases = (rows: readonly BindingRow[]): Record<string, string> =>
  Object.fromEntries(
    [
      ...new Set(
        itemsOf(rows)
          .filter((item) => item.type === "workflow")
          .map((item) => item.name),
      ),
    ]
      .filter((name) => workflowBindingName(name) !== name)
      .sort()
      .map((name) => [name, workflowBindingName(name)]),
  );

/**
 * The celld `wrangler.json` keys for a Worker's bindings: KV namespaces, D1
 * databases, R2 buckets, Queue producers and consumers, service bindings to
 * the App's other Workers, Dynamic Worker loaders, the Workflows it hosts,
 * and the Durable Object namespaces it hosts, each of whose classes a migration
 * creates as SQLite-backed, and the containers those classes run. Assumes {@link refusalOf} found nothing and every
 * value is resolved.
 *
 * @param rows - The Worker's binding data.
 * @param script - The Worker's script name.
 * @param consumers - The Worker's Queue Consumers, as {@link consumerEntry}
 *   gives them.
 * @returns The config keys, empty when the Worker binds nothing.
 */
export const bindingConfig = (
  rows: readonly BindingRow[],
  script: string | undefined,
  consumers: readonly Record<string, unknown>[] = [],
): Record<string, unknown> => {
  const byName = new Map<string, Item>();
  for (const item of itemsOf(rows)) {
    byName.set(item.name, item);
  }
  const items = [...byName.values()].sort((a, b) => a.name.localeCompare(b.name));
  const entries = (type: string) =>
    items.filter((item) => item.type === type).map((item) => celldEntry(item));
  const classes = hostedClasses(rows, script);
  const producers = entries("queue");
  const durableObjects = entries("durable_object_namespace");
  const queues = Object.fromEntries(
    Object.entries({
      producers,
      consumers: [...consumers].sort((a, b) => String(a.queue).localeCompare(String(b.queue))),
    }).filter(([, list]) => list.length > 0),
  );
  const config: Record<string, unknown> = {
    kv_namespaces: entries("kv_namespace"),
    d1_databases: entries("d1"),
    r2_buckets: entries("r2_bucket"),
    queues,
    durable_objects: durableObjects.length > 0 ? { bindings: durableObjects } : undefined,
    services: entries("service"),
    worker_loaders: entries("worker_loader"),
    // celld keeps a Workflow's instances as cells of a hidden class of this
    // script, so each one is hosted here.
    workflows: entries("workflow").map((entry) => ({ ...entry, script_name: script })),
    containers: containerEntries(rows),
    // celld keeps no migration history of its own, so each class gets the
    // step that creates it, every time.
    migrations: classes.map((className) => ({
      tag: `class:${className}`,
      new_sqlite_classes: [className],
    })),
  };
  return Object.fromEntries(Object.entries(config).filter(([, value]) => !isEmpty(value)));
};
