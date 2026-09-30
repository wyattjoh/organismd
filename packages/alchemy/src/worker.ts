// The Organism provider for Alchemy's stock `Cloudflare.Worker` type (ADR
// 0003): it builds the Worker into one module (ADR 0004) and stages it as an
// Artifact. Its App Commits it.
import * as Cloudflare from "alchemy/Cloudflare";
import { isResolved } from "alchemy/Diff";
import * as Provider from "alchemy/Provider";
import { Stack } from "alchemy/Stack";
import * as Data from "effect/Data";
import * as Effect from "effect/Effect";
import type * as rolldown from "rolldown";
import { type BuildInput, type Built, buildWorker, compatibility } from "./build.ts";
import * as Client from "./client.ts";
import { defaultScriptName, isScriptName } from "./name.ts";

/**
 * A Worker that uses something an Organism can't deploy.
 */
export class UnsupportedWorkerError extends Data.TaggedError("UnsupportedWorkerError")<{
  readonly message: string;
}> {}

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
 * Worker props an Organism has no equivalent for, or that later work adds.
 */
const UNSUPPORTED_PROPS = [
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
] as const satisfies (keyof Props)[];

/**
 * Refuses props and bindings an Organism can't deploy yet, so the plan fails
 * before anything is written.
 */
const validate = Effect.fn(function* (fqn: string, props: Props, bindings: readonly unknown[]) {
  const refuse = (message: string) =>
    Effect.fail(
      new UnsupportedWorkerError({
        message: `Organism: Worker ${fqn}: ${message}`,
      }),
    );
  for (const key of UNSUPPORTED_PROPS) {
    const value = props[key];
    if (value !== undefined && value !== null && !isEmpty(value)) {
      return yield* refuse(`\`${key}\` is not supported by an Organism`);
    }
  }
  if (props.bundle === false) {
    return yield* refuse("`bundle: false` is not supported; an Organism always builds the Worker");
  }
  if (typeof props.main !== "string") {
    return yield* refuse("`main` is required");
  }
  if (props.main.endsWith(".py")) {
    return yield* refuse("Python Workers are not supported");
  }
  if (props.env !== undefined && !isEmpty(props.env)) {
    return yield* refuse("`env` bindings are not supported yet");
  }
  if (bindings.length > 0) {
    return yield* refuse("bindings are not supported yet");
  }
  if (
    Object.values(props.exports ?? {}).some((value) => !Cloudflare.isDurableObjectExport(value))
  ) {
    return yield* refuse("Workflows are not supported");
  }
  if (props.name !== undefined && !isScriptName(props.name)) {
    return yield* refuse(
      `name ${JSON.stringify(props.name)} is not a valid script name; use 1 to 63 lowercase letters, digits, or dashes, starting and ending with a letter or digit`,
    );
  }
});

const isEmpty = (value: unknown) =>
  (Array.isArray(value) && value.length === 0) ||
  (typeof value === "object" && value !== null && Object.keys(value).length === 0);

const bindingsOf = (bindings: readonly { data: { bindings?: unknown[] } }[]) =>
  bindings.flatMap((binding) => binding.data.bindings ?? []);

// A plan builds each Worker to validate it and an apply builds it again; both
// run in one process, so the second reuses the first's output.
const builds = new Map<string, Built>();

const build = Effect.fn(function* (fqn: string, props: Props) {
  const stack = yield* Stack;
  const external = props.isExternal === true;
  const input: BuildInput = {
    fqn,
    main: props.main as string,
    external,
    exports: (props.exports ?? {}) as Record<string, unknown>,
    compatibility: compatibility(props.compatibility, external),
    crons: props.crons ?? [],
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

const scriptName = (id: string, instanceId: string, props: Props) =>
  props.name === undefined ? defaultScriptName(id, instanceId) : Effect.succeed(props.name);

/**
 * The live Worker provider: builds and stages the Worker as an Artifact.
 * The returned attributes are synthetic (ADR 0003): the worker id and name
 * are the script name, the account id is the Organism's id, the URL is
 * empty, crons are echoed back, and `hash.bundle` is the staged Artifact's
 * id, which the App Commits.
 */
export const WorkerLive = () =>
  Provider.effect(
    Cloudflare.Worker,
    Effect.gen(function* () {
      const client = yield* Client.fromEnv().pipe(Effect.orDie);
      return {
        stables: ["workerId", "workerName", "accountId"],
        // For a create the engine calls `read` instead of `diff`, so the
        // plan-time build happens here too. There is no cloud script to
        // adopt, so it always reports whatever state already exists.
        read: Effect.fn(function* ({ fqn, olds, output }) {
          const props = olds as Props;
          yield* validate(fqn, props, []);
          yield* build(fqn, props);
          return output;
        }),
        diff: Effect.fn(function* ({ fqn, olds, news, newBindings, output }) {
          if (!isResolved(news) || !isResolved(newBindings)) {
            return { action: "update" } as const;
          }
          const props = news as Props;
          yield* validate(fqn, props, bindingsOf(newBindings));
          const built = yield* build(fqn, props);
          const renamed = (olds as Props | undefined)?.name !== props.name;
          return built.digest === output?.hash?.input && !renamed
            ? ({ action: "noop" } as const)
            : ({ action: "update" } as const);
        }),
        reconcile: Effect.fn(function* ({ id, fqn, instanceId, news, bindings }) {
          const props = news as Props;
          yield* validate(fqn, props, bindingsOf(bindings));
          const built = yield* build(fqn, props);
          const artifact = yield* client.stage(built.artifact);
          const name = yield* scriptName(id, instanceId, props);
          const attributes: WorkerAttributes = {
            workerId: name,
            workerName: name,
            namespace: undefined,
            logpush: undefined,
            url: undefined,
            urls: [],
            domain: undefined,
            tags: props.tags,
            durableObjectNamespaces: {},
            accountId: yield* client.organismId(),
            routes: [],
            crons: props.crons ?? [],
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
