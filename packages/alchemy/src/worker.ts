// The Organism provider for Alchemy's stock `Cloudflare.Worker` type (ADR
// 0003): it builds the Worker into one module (ADR 0004) and stages it as an
// Artifact. Its App Commits it.
import * as Cloudflare from "alchemy/Cloudflare";
import { isResolved } from "alchemy/Diff";
import * as Provider from "alchemy/Provider";
import { Stack } from "alchemy/Stack";
import * as Effect from "effect/Effect";
import type * as rolldown from "rolldown";
import { type BindingRow, bindingConfig, hostedClasses, refusalOf } from "./bindings.ts";
import { type BuildInput, type Built, buildWorker, compatibility, withConfig } from "./build.ts";
import { refuseUnsupported, UnsupportedWorkerError, workerPropsRefusal } from "./checks.ts";
import * as Client from "./client.ts";
import { defaultScriptName } from "./name.ts";

type WorkerAttributes = Cloudflare.Worker["Attributes"];

/**
 * The Worker props the provider reads, with the flag Alchemy sets on a Worker
 * declared without an Effect implementation.
 */
type Props = Cloudflare.WorkerProps & {
  isExternal?: boolean;
  build?: { output?: rolldown.OutputOptions };
};

/**
 * Refuses props an Organism can't deploy yet, so the plan fails before
 * anything is written.
 */
const validateProps = (fqn: string, props: Props) => {
  const refusal = workerPropsRefusal(props);
  return refusal === undefined ? Effect.void : refuse(fqn, refusal);
};

/**
 * Refuses binding data an Organism can't deploy, naming the binding or
 * class. `previousClasses` are the Durable Object classes the Worker hosted
 * before, none of which may go away.
 */
const validateBindings = (
  fqn: string,
  rows: readonly BindingRow[],
  script: string | undefined,
  previousClasses: readonly string[],
) => {
  const refusal = refusalOf(rows, { script, previousClasses });
  return refusal === undefined ? Effect.void : refuse(fqn, refusal);
};

const refuse = (fqn: string, message: string) =>
  Effect.fail(new UnsupportedWorkerError({ message: `Organism: Worker ${fqn}: ${message}` }));

/**
 * The Durable Object classes a deployed Worker hosts.
 */
const classesOf = (output: WorkerAttributes | undefined) =>
  Object.keys(output?.durableObjectNamespaces ?? {});

/**
 * The Worker's crons: its own plus those its bindings contribute.
 */
const cronsOf = (props: Props, bindings: readonly BindingRow[]) => [
  ...new Set([
    ...(props.crons ?? []),
    ...bindings.flatMap((row) => (row.data?.crons as string[] | undefined) ?? []),
  ]),
];

// A plan builds each Worker to validate it and an apply builds it again; both
// run in one process, so the second reuses the first's output.
const builds = new Map<string, Built>();

const build = Effect.fn(function* (fqn: string, props: Props, bindings: readonly BindingRow[]) {
  const stack = yield* Stack;
  const external = props.isExternal === true;
  const input: BuildInput = {
    fqn,
    main: props.main as string,
    external,
    // Only the class names: the exports themselves hold live constructors
    // and services.
    durableObjects: Object.entries(props.exports ?? {})
      .filter(([, value]) => Cloudflare.isDurableObjectExport(value))
      .map(([name]) => name)
      .sort(),
    compatibility: compatibility(props.compatibility, external),
    crons: cronsOf(props, bindings),
    stack: { name: stack.name, stage: stack.stage },
    output: props.build?.output,
  };
  const key = JSON.stringify(input);
  const cached = builds.get(key);
  if (cached !== undefined) {
    return cached;
  }
  const built = yield* buildWorker(input);
  builds.set(key, built);
  return built;
});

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
): Effect.Effect<string | undefined, never, any> =>
  props.name !== undefined
    ? Effect.succeed(isResolved(props.name) ? props.name : undefined)
    : output !== undefined
      ? Effect.succeed(output.workerName)
      : defaultScriptName(id, instanceId);

/**
 * The Worker built with its translated bindings.
 */
const buildWithBindings = Effect.fn(function* (
  fqn: string,
  props: Props,
  rows: readonly BindingRow[],
  script: string | undefined,
) {
  const built = yield* build(fqn, props, rows);
  return withConfig(built, bindingConfig(rows, script));
});

/**
 * The live Worker provider: builds and stages the Worker as an Artifact.
 * The returned attributes are synthetic (ADR 0003): the worker id and name
 * are the script name, the account id is the Organism's id, the URL is
 * empty, crons are echoed back, `durableObjectNamespaces` maps each hosted
 * Durable Object class to its namespace, and `hash.bundle` is the staged
 * Artifact's id, which the App Commits.
 */
export const WorkerLive = () =>
  Provider.effect(
    Cloudflare.Worker,
    Effect.gen(function* () {
      const client = yield* Client.fromEnv().pipe(Effect.orDie);
      return {
        stables: ["workerId", "workerName", "accountId"],
        // For a create the engine calls `read` instead of `diff`, so the
        // plan-time checks and build happen here too, against the bindings
        // the stack has registered so far. There is no cloud script to
        // adopt, so it always reports whatever state already exists. A
        // destroy recovering an interrupted create also calls `read`; the
        // Worker isn't declared then, and there is nothing to check.
        read: Effect.fn(function* ({ id, fqn, instanceId, olds, output }) {
          const stack = yield* Stack;
          if (stack.resources[fqn] === undefined) {
            return output;
          }
          yield* refuseUnsupported();
          const props = olds as Props;
          const rows = (stack.bindings[fqn] ?? []) as BindingRow[];
          const script = yield* scriptName(id, instanceId, props, output);
          yield* validateProps(fqn, props);
          yield* validateBindings(fqn, rows, script, classesOf(output));
          yield* build(fqn, props, rows);
          return output;
        }),
        diff: Effect.fn(function* ({ id, fqn, instanceId, olds, news, newBindings, output }) {
          yield* refuseUnsupported();
          const rows = newBindings as BindingRow[];
          if (!isResolved(news)) {
            yield* validateBindings(fqn, rows, output?.workerName, classesOf(output));
            return { action: "update" } as const;
          }
          const props = news as Props;
          const script = yield* scriptName(id, instanceId, props, output);
          yield* validateProps(fqn, props);
          yield* validateBindings(fqn, rows, script, classesOf(output));
          if (!isResolved(newBindings)) {
            return { action: "update" } as const;
          }
          const built = yield* buildWithBindings(fqn, props, rows, script);
          const renamed = (olds as Props | undefined)?.name !== props.name;
          return built.digest === output?.hash?.input && !renamed
            ? ({ action: "noop" } as const)
            : ({ action: "update" } as const);
        }),
        reconcile: Effect.fn(function* ({ id, fqn, instanceId, news, bindings, output }) {
          const props = news as Props;
          const rows = bindings as BindingRow[];
          const name = (yield* scriptName(id, instanceId, props, output)) as string;
          // The plan checked these already; nothing unsupported is staged
          // even if a binding changed after planning.
          yield* validateProps(fqn, props);
          yield* validateBindings(fqn, rows, name, classesOf(output));
          const built = yield* buildWithBindings(fqn, props, rows, name);
          const artifact = yield* client.stage(built.artifact);
          const attributes: WorkerAttributes = {
            workerId: name,
            workerName: name,
            namespace: undefined,
            logpush: undefined,
            url: undefined,
            urls: [],
            domain: undefined,
            tags: props.tags,
            durableObjectNamespaces: Object.fromEntries(
              hostedClasses(rows, name).map((className) => [className, `${name}:${className}`]),
            ),
            accountId: yield* client.organismId(),
            routes: [],
            crons: cronsOf(props, rows),
            hash: {
              assets: undefined,
              bundle: artifact,
              input: built.digest,
              additionalWorkspaces: undefined,
            },
          };
          return attributes;
        }),
        // Staged Artifacts are content-addressed and shared, so nothing is
        // deleted; the App's delete removes the Deployment.
        delete: () => Effect.void,
      };
    }),
  );
