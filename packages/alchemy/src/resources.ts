// Identity-only providers for the stock Cloudflare data resources: KV
// namespaces, D1 databases, Queues, and R2 buckets. On an Organism each one
// is just a name that celld resolves inside the binding App's Prefix, so
// creating one writes nothing, its id is its name, and deleting it is a
// no-op; the data goes when the App's Prefix does (ADR 0007).
import * as Cloudflare from "alchemy/Cloudflare";
import { isResolved } from "alchemy/Diff";
import { createPhysicalName } from "alchemy/PhysicalName";
import * as Provider from "alchemy/Provider";
import { Stack } from "alchemy/Stack";
import * as Data from "effect/Data";
import * as Effect from "effect/Effect";
import type * as Layer from "effect/Layer";
import type { BindingRow } from "./bindings.ts";
import * as Client from "./client.ts";

/**
 * A data resource that uses something an Organism can't provide.
 */
export class UnsupportedResourceError extends Data.TaggedError("UnsupportedResourceError")<{
  readonly message: string;
}> {}

/**
 * How one data resource type maps onto an Organism.
 */
type Spec<Props, Attributes> = {
  /**
   * What the resource is called in messages, such as `KV namespace`.
   */
  kind: string;
  /**
   * The binding type the stock binding layer records for it.
   */
  binding: string;
  /**
   * Attributes that never change without a replacement: the name, the id,
   * and the account.
   */
  stables: (keyof Attributes & string)[];
  /**
   * The name the resource's props pin, if any.
   */
  pinned: (props: Props) => string | undefined;
  /**
   * The generated name for a resource that pins none.
   */
  generate: (id: string) => Effect.Effect<string, never, any>;
  /**
   * Why celld can't use `name`, or `undefined` when it can.
   */
  checkName: (name: string) => string | undefined;
  /**
   * Why an Organism can't honor the props, or `undefined` when it can.
   */
  checkProps: (props: Props) => string | undefined;
  /**
   * The resource's attributes, whose id is its name.
   */
  attributes: (name: string, props: Props, accountId: string) => Attributes;
  /**
   * The name recorded in existing attributes.
   */
  nameOf: (attributes: Attributes) => string;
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
    return value !== undefined && value !== false && !(Array.isArray(value) && value.length === 0);
  });
  return key === undefined ? undefined : `\`${key}\` is not supported by an Organism`;
};

const jurisdiction = (value: unknown) =>
  value !== undefined && value !== "default"
    ? `jurisdiction ${JSON.stringify(value)} is not supported; celld has none`
    : undefined;

/**
 * Warns when the resource is bound from Workers of more than one App. Each
 * App resolves the name inside its own Prefix, so those Apps don't share the
 * data.
 */
const warnShared = Effect.fn(function* (id: string, kind: string, binding: string) {
  const stack = yield* Stack;
  const binders = new Set(
    Object.entries(stack.bindings)
      .filter(([, rows]) =>
        (rows as BindingRow[]).some(
          (row) =>
            row.sid === id &&
            ((row.data?.bindings as { type?: unknown }[] | undefined) ?? []).some(
              (item) => item.type === binding,
            ),
        ),
      )
      .map(([fqn]) => fqn),
  );
  const apps = Object.values(stack.resources)
    .filter(
      (resource) =>
        resource.Type === "Organism.App" &&
        binders.has((resource.Props as { worker?: { FQN?: string } })?.worker?.FQN ?? ""),
    )
    .map((resource) => resource.FQN)
    .sort();
  if (apps.length > 1) {
    yield* Effect.logWarning(
      `Organism: ${kind} ${id} is bound from more than one App (${apps.join(", ")}); each App keeps its own copy in its own Prefix, so they don't share data`,
    );
  }
});

/**
 * A live identity-only provider for one data resource type.
 */
const identity = <Props, Attributes>(
  resource: any,
  spec: Spec<Props, Attributes>,
): Layer.Layer<any, never, any> =>
  Provider.effect(
    resource,
    Effect.gen(function* () {
      const client = yield* Client.fromEnv().pipe(Effect.orDie);
      const refuse = (id: string, message: string) =>
        Effect.fail(
          new UnsupportedResourceError({ message: `Organism: ${spec.kind} ${id}: ${message}` }),
        );
      // The pinned name, else the one it already has, else a new one.
      const nameFor = Effect.fn(function* (
        id: string,
        props: Props,
        output: Attributes | undefined,
      ) {
        const pinned = spec.pinned(props);
        if (pinned !== undefined) {
          return pinned;
        }
        return output !== undefined ? spec.nameOf(output) : yield* spec.generate(id);
      });
      const check = Effect.fn(function* (id: string, props: Props, name: string) {
        const propsRefusal = spec.checkProps(props);
        if (propsRefusal !== undefined) {
          return yield* refuse(id, propsRefusal);
        }
        const nameRefusal = spec.checkName(name);
        if (nameRefusal !== undefined) {
          return yield* refuse(
            id,
            `name ${JSON.stringify(name)} is not one celld accepts; ${nameRefusal}`,
          );
        }
      });
      return {
        stables: spec.stables,
        // A create plans through `read`. There is nothing on organismd to
        // find, so it reports whatever state already exists.
        read: Effect.fn(function* ({ id, fqn, olds, output }) {
          const stack = yield* Stack;
          const props = (olds ?? {}) as Props;
          if (stack.resources[fqn] !== undefined && isResolved(props)) {
            yield* check(id, props, yield* nameFor(id, props, output));
            yield* warnShared(id, spec.kind, spec.binding);
          }
          return output;
        }),
        diff: Effect.fn(function* ({ id, news, output }) {
          if (!isResolved(news)) {
            return undefined;
          }
          const props = (news ?? {}) as Props;
          const name = yield* nameFor(id, props, output);
          yield* check(id, props, name);
          yield* warnShared(id, spec.kind, spec.binding);
          // The name is the identity, so a new one is a new resource.
          if (output !== undefined && name !== spec.nameOf(output)) {
            return { action: "replace" } as const;
          }
          return undefined;
        }),
        reconcile: Effect.fn(function* ({ id, news, output }) {
          const props = (news ?? {}) as Props;
          const name = yield* nameFor(id, props, output);
          yield* check(id, props, name);
          return spec.attributes(name, props, yield* client.organismId());
        }),
        delete: () => Effect.void,
      };
    }) as any,
  ) as any;

/**
 * The KV namespace provider: its `namespaceId` is its title.
 */
export const NamespaceLive = () =>
  identity<Cloudflare.KV.NamespaceProps, Cloudflare.KV.Namespace["Attributes"]>(
    Cloudflare.KV.Namespace,
    {
      kind: "KV namespace",
      binding: "kv_namespace",
      stables: ["title", "namespaceId", "accountId"],
      pinned: (props) => props.title,
      generate: (id) => createPhysicalName({ id }),
      checkName: cellScopeName,
      checkProps: () => undefined,
      attributes: (title, _props, accountId) => ({
        title,
        namespaceId: title,
        supportsUrlEncoding: true,
        accountId,
      }),
      nameOf: (attributes) => attributes.title,
    },
  );

/**
 * The D1 database provider: its `databaseId` is its name, which is how
 * celld identifies it.
 */
export const DatabaseLive = () =>
  identity<Cloudflare.D1.DatabaseProps, Cloudflare.D1.Database["Attributes"]>(
    Cloudflare.D1.Database,
    {
      kind: "D1 database",
      binding: "d1",
      stables: ["databaseId", "databaseName", "accountId"],
      pinned: (props) => props.name,
      generate: (id) => createPhysicalName({ id }),
      checkName: cellScopeName,
      checkProps: (props) =>
        jurisdiction(props.jurisdiction) ??
        unsupportedProp(props as Record<string, unknown>, ["migrations", "importFiles", "clone"]),
      attributes: (name, props, accountId) => ({
        databaseId: name,
        databaseName: name,
        jurisdiction: "default",
        readReplication: props.readReplication,
        accountId,
        migrationsDir: undefined,
        migrationsTable: undefined,
        migrationsHashes: {},
        importHashes: {},
      }),
      nameOf: (attributes) => attributes.databaseName,
    },
  );

/**
 * The Queue provider: its `queueId` is its name.
 */
export const QueueLive = () =>
  identity<Cloudflare.Queues.QueueProps, Cloudflare.Queues.Queue["Attributes"]>(
    Cloudflare.Queues.Queue,
    {
      kind: "Queue",
      binding: "queue",
      stables: ["queueId", "queueName", "accountId"],
      pinned: (props) => props.name,
      generate: (id) =>
        createPhysicalName({ id, maxLength: 63 }).pipe(Effect.map((name) => name.toLowerCase())),
      checkName: cellScopeName,
      checkProps: () => undefined,
      attributes: (name, _props, accountId) => ({ queueId: name, queueName: name, accountId }),
      nameOf: (attributes) => attributes.queueName,
    },
  );

/**
 * The R2 bucket provider: its `bucketName` is its name.
 */
export const BucketLive = () =>
  identity<Cloudflare.R2.BucketProps, Cloudflare.R2.Bucket["Attributes"]>(Cloudflare.R2.Bucket, {
    kind: "R2 bucket",
    binding: "r2_bucket",
    stables: ["bucketName", "accountId"],
    pinned: (props) => props.name,
    generate: (id) =>
      createPhysicalName({ id, maxLength: 63 }).pipe(Effect.map((name) => name.toLowerCase())),
    checkName: bucketName,
    checkProps: (props) =>
      jurisdiction(props.jurisdiction) ??
      unsupportedProp(props as Record<string, unknown>, [
        "domains",
        "publicAccess",
        "lifecycleRules",
        "cors",
      ]),
    attributes: (name, props, accountId) => ({
      bucketName: name as Cloudflare.R2.Bucket["Attributes"]["bucketName"],
      storageClass: props.storageClass ?? "Standard",
      jurisdiction: "default",
      location: undefined,
      accountId,
      domains: [],
      lifecycleRules: [],
      cors: [],
      publicDomain: undefined,
    }),
    nameOf: (attributes) => attributes.bucketName,
  });
