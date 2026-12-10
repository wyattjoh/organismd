// Identity-only providers for the stock Cloudflare data resources: KV
// namespaces, D1 databases, Queues, and R2 buckets. On an Organism each one
// is just a name that celld resolves inside the binding App's Prefix, so
// creating one writes nothing, its id is its name, and deleting it is a
// no-op; the data goes when the App's Prefix does (ADR 0007). Queue Consumers
// are identity-only too: the consuming Worker's Artifact carries them, and so
// are Containers: the Worker hosting a Container's class carries it, and
// Workflows: the Worker declaring one carries it. Domain's backfill reports
// complete at once (`domain.ts`).
import * as Cloudflare from "@alchemy.run/cloudflare";
import { generateWorkflowName } from "@alchemy.run/cloudflare/Workflows/WorkflowName";
import { havePropsChanged, isResolved } from "alchemy/Diff";
import { createPhysicalName } from "alchemy/PhysicalName";
import * as Provider from "alchemy/Provider";
import { Stack } from "alchemy/Stack";
import * as Effect from "effect/Effect";
import type * as Layer from "effect/Layer";
import type { BindingRow } from "./bindings.ts";
import {
  D1_CHECK,
  type DataCheck,
  dataRefusal,
  KV_CHECK,
  isWorkerAccessEnrollment,
  QUEUE_CHECK,
  R2_CHECK,
  refuseUnsupported,
  refuseUnsupportedIfDeclared,
  UnsupportedResourceError,
} from "./checks.ts";
import * as Client from "./client.ts";
import { migrationsInput } from "./d1.ts";
import {
  Backfill,
  type BackfillAttrs,
  type BackfillProps,
  backfillWarning,
  sameTargets,
} from "./domain.ts";
import { componentsOf, localAccessId } from "./graph.ts";
import {
  type ContainerProps,
  containerRefusal,
  DEFAULT_MAX_INSTANCES,
  encodeSettings,
  provisionalSettings,
} from "./containers.ts";
import { planWarning } from "./warnings.ts";
import { workflowPropsRefusal, workflowRemovalWarning } from "./workflows.ts";

/**
 * How one data resource type maps onto an Organism.
 */
type Spec<Props, Attributes> = {
  /**
   * What an Organism refuses about the resource.
   */
  check: DataCheck<Props>;
  /**
   * Attributes that never change without a replacement: the name, the id,
   * and the account.
   */
  stables: (keyof Attributes & string)[];
  /**
   * The generated name for a resource that pins none.
   */
  generate: (id: string) => Effect.Effect<string, never, any>;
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
 * Warns when the resource is bound from Workers of more than one App, the
 * Workers of one component, named by its anchor. Each App resolves the name inside its own
 * Prefix, so those Apps don't share the data.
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
  const apps = componentsOf(stack)
    .filter((component) => component.workers.some((fqn) => binders.has(fqn)))
    .map((component) => component.anchor ?? component.workers[0])
    .sort();
  if (apps.length > 1) {
    yield* planWarning(
      `${kind} ${id} is bound from more than one App (${apps.join(", ")}); each App keeps its own copy in its own Prefix, so they don't share data`,
    );
  }
});

/**
 * A live identity-only provider for one data resource type.
 *
 * `Provider.effect` ties a provider's types to one concrete resource, which a
 * helper generic over four of them can't name, so the resource and the
 * provider are `any` here; each caller fixes `Props` and `Attributes`.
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
          new UnsupportedResourceError({
            message: `Organism: ${spec.check.kind} ${id}: ${message}`,
          }),
        );
      // The pinned name, else the one it already has, else a new one.
      const nameFor = Effect.fn(function* (
        id: string,
        props: Props,
        output: Attributes | undefined,
      ) {
        const pinned = spec.check.pinned(props);
        if (pinned !== undefined) {
          return pinned;
        }
        return output !== undefined ? spec.nameOf(output) : yield* spec.generate(id);
      });
      const check = (id: string, props: Props, name: string) => {
        const refusal = dataRefusal(spec.check, props, name);
        return refusal === undefined ? Effect.void : refuse(id, refusal);
      };
      return {
        stables: spec.stables,
        // A create plans through `read`. There is nothing on organismd to
        // find, so it reports whatever state already exists.
        read: Effect.fn(function* ({ id, fqn, olds, output }) {
          const stack = yield* Stack;
          const props = (olds ?? {}) as Props;
          if (stack.resources[fqn] !== undefined) {
            yield* refuseUnsupported();
            yield* check(id, props, yield* nameFor(id, props, output));
            yield* warnShared(id, spec.check.kind, spec.check.binding);
          }
          return output;
        }),
        diff: Effect.fn(function* ({ id, news, output }) {
          yield* refuseUnsupported();
          if (!isResolved(news)) {
            return undefined;
          }
          const props = (news ?? {}) as Props;
          const name = yield* nameFor(id, props, output);
          yield* check(id, props, name);
          yield* warnShared(id, spec.check.kind, spec.check.binding);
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
      check: KV_CHECK,
      stables: ["title", "namespaceId", "accountId"],
      generate: (id) => createPhysicalName({ id }),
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
 * celld identifies it. Its migrations ship in the Artifact of each Worker
 * binding it, and organismd applies them at Commit (ADR 0020).
 */
export const DatabaseLive = () =>
  identity<Cloudflare.D1.DatabaseProps, Cloudflare.D1.Database["Attributes"]>(
    Cloudflare.D1.Database,
    {
      check: D1_CHECK,
      stables: ["databaseId", "databaseName", "accountId"],
      generate: (id) => createPhysicalName({ id }),
      attributes: (name, props, accountId) => {
        // The Workers binding it ship its migrations (`d1.ts`), reading
        // these when its `migrations` wait on another resource.
        const migrations = migrationsInput(props.migrations);
        return {
          databaseId: name,
          databaseName: name,
          jurisdiction: "default",
          readReplication: props.readReplication,
          accountId,
          migrationsDir: migrations.kind === "dir" ? migrations.dir : undefined,
          migrationsTable: migrations.kind === "dir" ? migrations.table : undefined,
          migrationsHashes: {},
          importHashes: {},
        };
      },
      nameOf: (attributes) => attributes.databaseName,
    },
  );

/**
 * A generated Queue or R2 bucket name: Alchemy's physical name, lowercased
 * and at most 63 characters.
 */
const lowercasePhysicalName = (id: string) =>
  createPhysicalName({ id, maxLength: 63 }).pipe(Effect.map((name) => name.toLowerCase()));

/**
 * The Queue provider: its `queueId` is its name.
 */
export const QueueLive = () =>
  identity<Cloudflare.Queues.QueueProps, Cloudflare.Queues.Queue["Attributes"]>(
    Cloudflare.Queues.Queue,
    {
      check: QUEUE_CHECK,
      stables: ["queueId", "queueName", "accountId"],
      generate: lowercasePhysicalName,
      // QUEUE_CHECK refuses every setting, so each is Cloudflare's default.
      attributes: (name, _props, accountId) => ({
        queueId: name,
        queueName: name,
        accountId,
        jurisdiction: undefined,
        messageRetentionPeriod: 345600,
        deliveryDelay: 0,
        deliveryPaused: false,
      }),
      nameOf: (attributes) => attributes.queueName,
    },
  );

/**
 * The R2 bucket provider: its `bucketName` is its name.
 */
export const BucketLive = () =>
  identity<Cloudflare.R2.BucketProps, Cloudflare.R2.Bucket["Attributes"]>(Cloudflare.R2.Bucket, {
    check: R2_CHECK,
    stables: ["bucketName", "accountId"],
    generate: lowercasePhysicalName,
    attributes: (name, props, accountId) => ({
      bucketName: name as Cloudflare.R2.Bucket["Attributes"]["bucketName"],
      storageClass: props.storageClass ?? "Standard",
      jurisdiction: "default",
      location: undefined,
      accountId,
      domains: [],
      lifecycleRules: [],
      cors: [],
      locks: undefined,
      localUploads: undefined,
      publicDomain: undefined,
    }),
    nameOf: (attributes) => attributes.bucketName,
  });

/**
 * The Queue Consumer provider. celld attaches a consumer when its Worker is
 * deployed, so the Worker provider folds every Consumer into its Worker's
 * Artifact (ADR 0004) and the Consumer itself writes nothing. Deleting one
 * changes its Worker's Artifact, whose next Commit detaches it.
 */
export const ConsumerLive = () =>
  Provider.effect(
    Cloudflare.Queues.Consumer,
    Effect.gen(function* () {
      const client = yield* Client.fromEnv().pipe(Effect.orDie);
      return {
        stables: ["consumerId", "accountId"],
        read: ({ fqn, output }) => refuseUnsupportedIfDeclared(fqn).pipe(Effect.as(output)),
        diff: () => refuseUnsupported().pipe(Effect.as(undefined)),
        reconcile: Effect.fn(function* ({ news }) {
          const props = news as Cloudflare.Queues.ConsumerProps;
          return {
            consumerId: `${props.scriptName}:${props.queueId}`,
            queueId: props.queueId,
            scriptName: props.scriptName,
            accountId: yield* client.organismId(),
            deadLetterQueue: props.deadLetterQueue,
            settings: props.settings,
          };
        }),
        delete: () => Effect.void,
      };
    }),
  );

const ACCESS_ACCOUNT = "organism:synthetic-access";

const refuseAccessLookup = () =>
  Effect.fail(
    new UnsupportedResourceError({
      message: "Organism: Access lookup is not supported; declare a local Policy or Group",
    }),
  );

/** Policy and Group identities are declarations, not cloud objects. */
export const AccessPolicyLive = () =>
  Provider.effect(
    Cloudflare.Access.Policy,
    Effect.succeed({
      stables: ["policyId", "accountId"] as const,
      read: ({ fqn, output }) => refuseUnsupportedIfDeclared(fqn).pipe(Effect.as(output)),
      diff: () => refuseUnsupported().pipe(Effect.as(undefined)),
      reconcile: Effect.fn(function* ({ fqn, news }) {
        yield* refuseUnsupported();
        const stack = yield* Stack;
        return {
          policyId: localAccessId(stack, "policy", fqn),
          name: news.name ?? `${stack.name}-${stack.stage}-${fqn}`,
          decision: news.decision,
          accountId: ACCESS_ACCOUNT,
          createdAt: undefined,
          updatedAt: undefined,
        };
      }),
      lookup: refuseAccessLookup,
      delete: () => Effect.void,
    }),
  );

export const AccessGroupLive = () =>
  Provider.effect(
    Cloudflare.Access.Group,
    Effect.succeed({
      stables: ["groupId", "accountId"] as const,
      read: ({ fqn, output }) => refuseUnsupportedIfDeclared(fqn).pipe(Effect.as(output)),
      diff: () => refuseUnsupported().pipe(Effect.as(undefined)),
      reconcile: Effect.fn(function* ({ fqn, news }) {
        yield* refuseUnsupported();
        const stack = yield* Stack;
        return {
          groupId: localAccessId(stack, "group", fqn),
          name: news.name ?? `${stack.name}-${stack.stage}-${fqn}`,
          accountId: ACCESS_ACCOUNT,
          isDefault: undefined,
        };
      }),
      lookup: refuseAccessLookup,
      delete: () => Effect.void,
    }),
  );

/** Alchemy synthesizes an Application for inline access; it never provisions anything here. */
export const AccessApplicationLive = () => {
  const check = Effect.fn(function* (fqn: string) {
    yield* refuseUnsupported();
    const stack = yield* Stack;
    if (!isWorkerAccessEnrollment(stack, fqn)) {
      return yield* new UnsupportedResourceError({
        message: `Organism: Access Application ${fqn}: only dedicated Worker enrollments are supported`,
      });
    }
    return stack;
  });
  return Provider.effect(
    Cloudflare.Access.Application,
    Effect.succeed({
      stables: ["applicationId", "accountId"] as const,
      read: ({ fqn, output }) => refuseUnsupportedIfDeclared(fqn).pipe(Effect.as(output)),
      diff: ({ fqn }) => check(fqn).pipe(Effect.as(undefined)),
      reconcile: Effect.fn(function* ({ fqn, news }) {
        const stack = yield* check(fqn);
        return {
          applicationId: localAccessId(stack, "application", fqn),
          name: news.name ?? `${stack.name}-${stack.stage}-${fqn}`,
          type: "self_hosted" as const,
          domain: "",
          aud: "",
          destinations: undefined,
          oauthConfiguration: undefined,
          saasApp: undefined,
          accountId: ACCESS_ACCOUNT,
          createdAt: undefined,
          updatedAt: undefined,
        };
      }),
      lookup: refuseAccessLookup,
      delete: () => Effect.void,
    }),
  );
};

type WorkflowProps = Cloudflare.WorkflowResourceProps;
type WorkflowAttributes = Cloudflare.WorkflowResourceAttrs;

/**
 * The Workflow provider. celld runs a Workflow in the Worker that
 * declares it, so the Worker provider puts each Workflow binding in its
 * Worker's Artifact and the Workflow itself writes nothing; its instances
 * live in the App's Prefix. Its host is its `scriptName`, or, for a pinned
 * `workflowName`, the Worker its binding data names, as in Alchemy's own
 * provider, whose name it derives the same way. Deleting one is a no-op; the
 * Worker's next Commit leaves it out.
 */
export const WorkflowLive = () =>
  Provider.effect(
    Cloudflare.WorkflowResource,
    Effect.gen(function* () {
      const client = yield* Client.fromEnv().pipe(Effect.orDie);
      const refuse = (id: string, message: string) =>
        Effect.fail(
          new UnsupportedResourceError({ message: `Organism: Workflow ${id}: ${message}` }),
        );
      const check = (id: string, props: WorkflowProps) => {
        const refusal = workflowPropsRefusal(props as unknown as Record<string, unknown>);
        return refusal === undefined ? Effect.void : refuse(id, refusal);
      };
      const attributes = Effect.fn(function* (
        id: string,
        props: WorkflowProps,
        output: WorkflowAttributes | undefined,
        bindings: readonly { data: { scriptName: string } }[],
      ) {
        const scripts = [
          ...new Set(
            [props.scriptName, ...bindings.map((binding) => binding.data.scriptName)].filter(
              (name) => name !== undefined,
            ),
          ),
        ].sort();
        if (scripts.length !== 1) {
          return yield* refuse(
            id,
            scripts.length === 0
              ? "no Worker hosts it; a Workflow needs exactly one hosting Worker"
              : `it is hosted by Workers ${scripts.join(", ")}; a Workflow needs exactly one hosting Worker`,
          );
        }
        const scriptName = scripts[0]!;
        // An unpinned name follows its class, as on Cloudflare.
        const workflowName =
          props.workflowName ??
          (output?.className === props.className ? output?.workflowName : undefined) ??
          (yield* generateWorkflowName(scriptName, props.className));
        return {
          workflowId: workflowName,
          workflowName,
          className: props.className,
          scriptName,
          accountId: yield* client.organismId(),
          schedules: [],
          jurisdiction: undefined,
        } satisfies WorkflowAttributes;
      });
      return {
        stables: ["workflowId", "workflowName", "accountId"],
        read: ({ fqn, output }) => refuseUnsupportedIfDeclared(fqn).pipe(Effect.as(output)),
        diff: Effect.fn(function* ({ id, news, output, oldBindings, newBindings }) {
          yield* refuseUnsupported();
          if (!isResolved(news)) {
            return undefined;
          }
          const props = news as WorkflowProps;
          yield* check(id, props);
          // A new name, pinned or following a new class, is a new Workflow;
          // the old one's instances stay behind.
          if (
            output !== undefined &&
            (typeof props.workflowName === "string"
              ? props.workflowName !== output.workflowName
              : props.workflowName === undefined && props.className !== output.className)
          ) {
            yield* planWarning(workflowRemovalWarning(id, output.workflowName, output.scriptName));
            return { action: "replace" } as const;
          }
          if (!isResolved(newBindings) || havePropsChanged(oldBindings, newBindings)) {
            return { action: "update" } as const;
          }
          return undefined;
        }),
        reconcile: Effect.fn(function* ({ id, news, output, bindings }) {
          const props = news as WorkflowProps;
          yield* check(id, props);
          return yield* attributes(id, props, output, bindings);
        }),
        delete: () => Effect.void,
      };
    }),
  );

/**
 * The provider of Domain's backfill. An Organism has no Workflows API for the
 * deploy to start the model's runs through and wait on, so it calls nothing
 * and reports the backfill complete at once; the model's first call in each
 * isolate starts the runs, and the plan warns so (`backfillWarnings`).
 * Its instance id names the targets, so a new set records a new one.
 */
export const BackfillLive = () =>
  Provider.effect(
    Backfill,
    Effect.gen(function* () {
      const client = yield* Client.fromEnv().pipe(Effect.orDie);
      return {
        stables: ["accountId", "workflowName"],
        read: ({ fqn, output }) => refuseUnsupportedIfDeclared(fqn).pipe(Effect.as(output)),
        diff: Effect.fn(function* ({ olds, news }) {
          yield* refuseUnsupported();
          if (!isResolved(news)) {
            return { action: "update" } as const;
          }
          const props = news as BackfillProps;
          if (
            olds.workflowName !== props.workflowName ||
            !sameTargets(olds.targets, props.targets)
          ) {
            return { action: "update" } as const;
          }
          return undefined;
        }),
        // A first deploy's plan can't read a backfill whose props wait on its
        // Worker, so the deploy warns too.
        reconcile: Effect.fn(function* ({ id, instanceId, news, output }) {
          const props = news as BackfillProps;
          if (output === undefined || !sameTargets(output.targets, props.targets)) {
            yield* planWarning(backfillWarning(id));
          }
          return {
            accountId: yield* client.organismId(),
            workflowName: props.workflowName,
            instanceId: `organism:${instanceId}:${[...props.targets].sort().join("|")}`,
            targets: props.targets,
            status: "complete",
          } satisfies BackfillAttrs;
        }),
        delete: () => Effect.void,
      };
    }),
  );

type ContainerAttributes = Cloudflare.ContainerApplication["Attributes"];

/**
 * The Container provider. A container is nothing on its own on an Organism:
 * the Worker hosting its Durable Object class carries it in its Artifact, and
 * `celld deploy` pulls its image when the App Commits it. So it writes
 * nothing, its application id is its name, delete is a no-op, and its
 * `hash.image` hands its settings to that Worker. A bound Container and its
 * Worker read each other's attributes, so it precreates, with the same
 * attributes its reconcile gives.
 */
export const ContainerLive = () =>
  Provider.effect(
    Cloudflare.Container,
    Effect.gen(function* () {
      const client = yield* Client.fromEnv().pipe(Effect.orDie);
      // Refuses props an Organism can't run a container with.
      const check = (id: string, props: ContainerProps) => {
        const refusal = containerRefusal(props);
        return refusal === undefined
          ? Effect.void
          : Effect.fail(
              new UnsupportedResourceError({ message: `Organism: Container ${id}: ${refusal}` }),
            );
      };
      const attributes = Effect.fn(function* (
        id: string,
        props: ContainerProps,
        output: ContainerAttributes | undefined,
      ) {
        const name =
          typeof props.name === "string"
            ? props.name
            : (output?.applicationName ?? (yield* createPhysicalName({ id })));
        // A precreate may see props that wait on another resource, so it
        // gives the settings as soon as the image, type and cap are known,
        // whatever else waits; while they aren't, the Worker stages nothing.
        const settings = provisionalSettings(props);
        return {
          applicationId: name,
          applicationName: name,
          accountId: yield* client.organismId(),
          schedulingPolicy: "default",
          instances: 0,
          maxInstances: settings?.max_instances ?? DEFAULT_MAX_INSTANCES,
          constraints: undefined,
          affinities: undefined,
          configuration: {
            image: settings?.image ?? "",
            instanceType: settings?.instance_type,
          } as ContainerAttributes["configuration"],
          durableObjects: undefined,
          createdAt: "",
          version: 0,
          hash: settings === undefined ? undefined : { image: encodeSettings(settings) },
          dev: undefined,
        } satisfies ContainerAttributes;
      });
      return {
        stables: ["applicationId", "applicationName", "accountId"],
        read: ({ fqn, output }) => refuseUnsupportedIfDeclared(fqn).pipe(Effect.as(output)),
        diff: Effect.fn(function* ({ id, news }) {
          yield* refuseUnsupported();
          if (!isResolved(news)) {
            return undefined;
          }
          yield* check(id, news as ContainerProps);
          return undefined;
        }),
        precreate: Effect.fn(function* ({ id, news }) {
          return yield* attributes(id, news as ContainerProps, undefined);
        }),
        reconcile: Effect.fn(function* ({ id, news, output }) {
          const props = news as ContainerProps;
          yield* check(id, props);
          return yield* attributes(id, props, output);
        }),
        delete: () => Effect.void,
      };
    }),
  );
