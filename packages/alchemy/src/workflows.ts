// Workflows on an Organism. celld runs a Worker's Workflows inside
// it, keeping each instance as a cell of a hidden per-script class in the
// App's Prefix, so a Workflow is hosted by the Worker that declares it and is
// nothing on its own: the Worker's Artifact carries it as a celld `workflows`
// entry. What celld can't honor is refused at plan time, and removing a
// Workflow warns, since its instances stay behind.
import * as Cloudflare from "@alchemy.run/cloudflare";
import { isResourceState, State } from "alchemy/State";
import * as Effect from "effect/Effect";
import * as Option from "effect/Option";
import { crossWorkerWorkflowRefusal, isSet } from "./bindings.ts";
import {
  type Declared,
  declaredItemsOf,
  propsOf,
  recordedAppsOf,
  recordedWorkersOf,
  workerNamedBy,
} from "./graph.ts";

/**
 * The resource type of `Cloudflare.Workflow`.
 */
export const WORKFLOW_TYPE: string = Cloudflare.WorkflowResource.Type;

/**
 * Workflow props celld 0.6.3 has no equivalent for.
 */
const UNSUPPORTED_WORKFLOW_PROPS = ["limits", "schedules", "jurisdiction"] as const;

/**
 * celld's rule for a Workflow's name: 1 to 64 letters, digits, `-` and `_`,
 * not starting with `-`.
 */
export const isWorkflowName = (name: string) => /^[A-Za-z0-9_][A-Za-z0-9_-]{0,63}$/.test(name);

/**
 * Why an Organism can't deploy a Workflow with these props, or `undefined`
 * when it can. An empty `schedules` list counts as unset.
 *
 * @param props - The Workflow resource's props.
 * @returns The refusal, naming the prop.
 */
export const workflowPropsRefusal = (props: Record<string, unknown>): string | undefined => {
  const key = UNSUPPORTED_WORKFLOW_PROPS.find((key) => isSet(props[key]));
  if (key !== undefined) {
    return `\`${key}\` is not supported by an Organism; celld runs Workflows without step limits, schedules or jurisdictions`;
  }
  const name = props.workflowName;
  return typeof name === "string" && !isWorkflowName(name)
    ? `\`workflowName\` ${JSON.stringify(name)} is not one celld accepts; use 1 to 64 letters, digits, \`-\` and \`_\`, not starting with \`-\``
    : undefined;
};

/**
 * Why the Worker `fqn`'s Workflow bindings can't be deployed, or `undefined`
 * when they can: one whose `scriptName` names another Worker, of this stack
 * (even while that Worker's name waits on the plan) or not, is refused. A
 * literal naming no pinned Worker is left for the Worker's own checks, which
 * know its script name.
 */
export const crossWorkerWorkflowSweep = (stack: Declared, fqn: string) => {
  for (const item of declaredItemsOf(stack, fqn)) {
    if (item.type !== "workflow" || item.scriptName === undefined) {
      continue;
    }
    const host = workerNamedBy(stack, item.scriptName);
    if (host === fqn) {
      continue;
    }
    if (host === undefined && typeof item.scriptName === "string") {
      if (propsOf(stack.resources[fqn] ?? {}).name === undefined) {
        continue;
      }
    }
    return crossWorkerWorkflowRefusal(
      item.name,
      String(item.className ?? item.name),
      host ??
        (typeof item.scriptName === "string" ? item.scriptName : "a Worker outside this stack"),
    );
  }
  return undefined;
};

/**
 * A Workflow as the stack's state records it.
 */
type RecordedWorkflow = {
  fqn: string;
  logicalId: string;
  workflowName: string;
  scriptName: string;
};

const readRecordedWorkflows = Effect.fn(function* (stack: { name: string; stage: string }) {
  const state = yield* yield* State;
  const fqns = yield* state.list({ stack: stack.name, stage: stack.stage });
  const rows = yield* Effect.forEach(
    fqns,
    (fqn) => state.get({ stack: stack.name, stage: stack.stage, fqn }),
    { concurrency: 16 },
  );
  return rows.flatMap((row): RecordedWorkflow[] =>
    isResourceState(row) && row.resourceType === WORKFLOW_TYPE && row.status !== "deleting"
      ? [
          {
            fqn: row.fqn,
            logicalId: row.logicalId,
            workflowName: String(row.attr?.workflowName),
            scriptName: String(row.attr?.scriptName),
          },
        ]
      : [],
  );
});

// Read once per command, as the recorded Workers are (`graph.ts`).
const recordedByStack = new WeakMap<object, readonly RecordedWorkflow[]>();

const recordedWorkflowsOf = Effect.fn(function* (stack: { name: string; stage: string }) {
  const cached = recordedByStack.get(stack);
  if (cached !== undefined) {
    return cached;
  }
  const recorded = Option.isSome(yield* Effect.serviceOption(State))
    ? yield* readRecordedWorkflows(stack)
    : [];
  recordedByStack.set(stack, recorded);
  return recorded;
});

/**
 * The plan warning for the Workflow `workflowName` the plan removes from the
 * Worker `host`.
 */
export const workflowRemovalWarning = (label: string, workflowName: string, host: string) =>
  `Workflow ${label} (${workflowName}) is removed from Worker ${host}: its instances error on their next activation, and their data stays in the App's Prefix`;

/**
 * The plan warnings for the Workflows the state records that the stack no
 * longer declares, while their App stays: celld errors an instance whose
 * Workflow is gone on its next activation and keeps its cells in the App's
 * Prefix. A Workflow whose App goes too goes with its Prefix.
 *
 * @param stack - The stack, with the name and stage its state is kept under.
 * @returns The warnings, in state order.
 */
export const workflowRemovalWarnings = Effect.fn(function* (
  stack: Declared & { name: string; stage: string },
) {
  const removed = (yield* recordedWorkflowsOf(stack)).filter(
    (workflow) => stack.resources[workflow.fqn] === undefined,
  );
  if (removed.length === 0) {
    return [];
  }
  const recorded = yield* recordedWorkersOf(stack);
  const apps = recordedAppsOf(recorded);
  return removed.flatMap((workflow) => {
    const host = recorded.find((worker) => worker.script === workflow.scriptName);
    if (host === undefined) {
      return [];
    }
    const app = apps.get(host.fqn);
    const stays =
      stack.resources[host.fqn] !== undefined ||
      (app !== undefined &&
        [...apps].some(([fqn, other]) => other === app && stack.resources[fqn] !== undefined));
    return stays
      ? [workflowRemovalWarning(workflow.logicalId, workflow.workflowName, host.fqn)]
      : [];
  });
});
