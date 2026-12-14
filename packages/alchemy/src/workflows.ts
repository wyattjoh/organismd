// Workflows run in the Worker that declares them and keep their instances
// in the App's Prefix. The Worker's Artifact carries one `workflows` entry
// per binding; identical definitions can have multiple binding names.
// Removing a Workflow warns, since its instances stay behind.
import * as Cloudflare from "@alchemy.run/cloudflare";
import * as Output from "alchemy/Output";
import * as Effect from "effect/Effect";
import { type BindingRow, crossWorkerWorkflowRefusal, isSet, type Item } from "./bindings.ts";
import {
  type Declared,
  declaredItemsOf,
  propsOf,
  recordedAppsOf,
  recordedRowsOf,
  recordedWorkersOf,
  workerNamedBy,
} from "./graph.ts";

/**
 * The resource type of `Cloudflare.Workflow`.
 */
export const WORKFLOW_TYPE: string = Cloudflare.WorkflowResource.Type;

/**
 * Workflow props the Organism provider does not support.
 */
const UNSUPPORTED_WORKFLOW_PROPS = ["limits", "schedules", "jurisdiction"] as const;

/**
 * An Organism's rule for a Workflow's name: 1 to 64 letters, digits, `-` and `_`,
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
    return `\`${key}\` is not supported by an Organism; Organism runs Workflows without step limits, schedules or jurisdictions`;
  }
  const name = props.workflowName;
  return typeof name === "string" && !isWorkflowName(name)
    ? `\`workflowName\` ${JSON.stringify(name)} is not one an Organism accepts; use 1 to 64 letters, digits, \`-\` and \`_\`, not starting with \`-\``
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
    if (isLookedUp(item.scriptName)) {
      return `Workflow binding ${item.name} binds a Workflow found with \`Workflow.lookup\`, which another Worker hosts; an Organism runs a Workflow only in the Worker that declares it, so expose RPC methods on the hosting Worker that use it and call them through \`bindWorker\``;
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
 * Whether `value` is an output of a Workflow resource, as a binding to a
 * Workflow found with `Workflow.lookup` names its host.
 */
const isLookedUp = (value: unknown) =>
  Output.isExpr(value) &&
  Object.values(Output.upstreamAny(value)).some((resource) => resource.Type === WORKFLOW_TYPE);

/**
 * How a message names what `value`, a Workflow's `scriptName`, refers to:
 * the Worker of the stack it names, else the literal, else the resources it
 * waits on.
 */
const hostLabel = (stack: Declared, value: unknown) =>
  workerNamedBy(stack, value) ??
  (typeof value === "string"
    ? value
    : `an output of ${Object.keys(Output.isExpr(value) ? Output.upstreamAny(value) : {})
        .sort()
        .join(", ")}`);

/**
 * `items` as an English list: `a`, `a and b`, `a, b and c`.
 */
const listed = (items: readonly string[]) =>
  items.length < 2 ? items.join("") : `${items.slice(0, -1).join(", ")} and ${items.at(-1)}`;

/**
 * Why the stack's Workflows can't be deployed, or `undefined` when they can:
 * An Organism runs a Workflow in the one Worker that declares it, so each needs
 * exactly one host, its `scriptName` or, for a pinned `workflowName`, the
 * Worker its binding data names. The hosts are named.
 */
export const workflowHostingRefusal = (stack: Declared) => {
  for (const resource of Object.values(stack.resources)) {
    if (resource.Type !== WORKFLOW_TYPE) {
      continue;
    }
    const values = [
      propsOf(resource).scriptName,
      ...((stack.bindings[resource.FQN] ?? []) as BindingRow[]).map((row) => row.data?.scriptName),
    ].filter((value) => value !== undefined);
    const hosts = [...new Set(values.map((value) => hostLabel(stack, value)))].sort();
    if (hosts.length === 0) {
      return `Workflow ${resource.LogicalId}: no Worker hosts it; declare it in the Worker that runs it, with \`Cloudflare.Workflow\` in an Effect-native Worker or in an ordinary Worker's \`env\``;
    }
    if (hosts.length > 1) {
      return `Workflow ${resource.LogicalId} is hosted by Workers ${listed(hosts)}; an Organism runs a Workflow only in the Worker that declares it, so host it in one Worker`;
    }
  }
  return undefined;
};

/**
 * Finds known class conflicts between a Worker's Workflow aliases. The daemon
 * checks the complete, resolved definitions at Commit.
 *
 * @param items - One Worker's declared or resolved binding items.
 * @param supported - Whether the daemon accepts separate aliases.
 * @returns A refusal naming both bindings, or `undefined` if none conflict.
 */
export const workflowAliasRefusal = (items: readonly Item[], supported = true) => {
  const seen = new Map<string, { binding: string; className: unknown }>();
  for (const item of items) {
    if (item.type !== "workflow") {
      continue;
    }
    const name = item.workflowName;
    const key =
      typeof name === "string"
        ? name
        : Output.isExpr(name)
          ? Object.values(Output.upstreamAny(name))
              .map((resource) => resource.LogicalId)
              .sort()
              .join(", ")
          : "";
    const className = item.className ?? item.name;
    if (key === "") {
      continue;
    }
    const identity = typeof name === "string" ? `name:${key}` : `resource:${key}`;
    const other = seen.get(identity);
    if (other !== undefined && other.binding !== item.name) {
      if (
        typeof className === "string" &&
        typeof other.className === "string" &&
        other.className !== className
      ) {
        return `Workflow ${key} has conflicting classes in bindings ${other.binding} and ${item.name}`;
      }
      if (!supported) {
        return `Workflow ${key} uses bindings ${other.binding} and ${item.name}; alias support requires a daemon advertising workerdWorkflowAliases at GET /status`;
      }
    }
    seen.set(identity, { binding: item.name, className });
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

/**
 * The Workflows the state of `stack` recorded when the command began. A
 * Workflow whose delete is under way is gone already.
 */
const recordedWorkflowsOf = Effect.fn(function* (stack: { name: string; stage: string }) {
  return (yield* recordedRowsOf(stack)).flatMap((row): RecordedWorkflow[] =>
    row.resourceType === WORKFLOW_TYPE && row.status !== "deleting"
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

/**
 * The plan warning for the Workflow `workflowName` the plan removes from the
 * Worker `host`.
 */
export const workflowRemovalWarning = (label: string, workflowName: string, host: string) =>
  `Workflow ${label} (${workflowName}) is removed from Worker ${host}: its instances error on their next activation, and their data stays in the App's Prefix`;

/**
 * The plan warnings for the Workflows the state records that the stack no
 * longer declares, while their App stays: organismd errors an instance whose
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
