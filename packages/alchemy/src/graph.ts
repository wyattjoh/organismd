// The graph of a stack's Workers: the service bindings between them, the
// components those bindings join into one App each (ADR 0013), and the
// Workers and Apps the stack's state records, against which a plan that
// would move a deployed Worker to another App is refused.
import { createHash } from "node:crypto";
import * as Cloudflare from "@alchemy.run/cloudflare";
import * as Output from "alchemy/Output";
import { isResourceState, State } from "alchemy/State";
import { isPlainData } from "alchemy/Util/data";
import * as Effect from "effect/Effect";
import * as Option from "effect/Option";
import { AWAITS_DATA, type BindingRow, itemsOf } from "./bindings.ts";

/**
 * The resources and binding data of a stack, as the checks read them.
 */
export type Declared = {
  resources: Record<string, { Type: string; FQN: string; LogicalId: string; Props?: unknown }>;
  bindings: Record<string, readonly unknown[] | undefined>;
  actions?: Record<string, { FQN: string; Input?: unknown; Captures?: unknown }> | undefined;
};

/**
 * A declared resource's props, as a record.
 *
 * @param resource - A resource of the stack.
 * @returns Its props, empty when it has none.
 */
export const propsOf = (resource: { Props?: unknown }) =>
  (resource.Props ?? {}) as Record<string, unknown>;

export const accessKindOf = (type: string) => {
  if (type === Cloudflare.Access.Policy.Type) return "policy";
  if (type === Cloudflare.Access.Group.Type) return "group";
  return undefined;
};

export type AccessStack = Declared & { name: string; stage: string };

/** Stable per declaration, and never mistaken for a Cloudflare or cap ID. */
export const localAccessId = (
  stack: Pick<AccessStack, "name" | "stage">,
  kind: NonNullable<ReturnType<typeof accessKindOf>> | "application",
  fqn: string,
) => {
  const hash = createHash("sha256")
    .update(JSON.stringify([stack.name, stack.stage, fqn]))
    .digest("hex");
  return `organism-access-${kind}:${hash}`;
};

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
 * The declared bindings of the Worker `fqn`, before any value resolves.
 *
 * @param stack - The stack's declared resources.
 * @param fqn - The Worker's FQN.
 * @returns Its binding items, in binding order.
 */
export const declaredItemsOf = (stack: Declared, fqn: string) =>
  itemsOf((stack.bindings[fqn] ?? []) as BindingRow[]);

/**
 * The FQNs of the Workers of the stack the Worker `fqn`'s service bindings
 * reach, in binding order.
 */
const boundWorkersOf = (stack: Declared, fqn: string) =>
  serviceEdgesOf(stack, fqn).map((edge) => edge.callee);

/**
 * A service binding between two Workers: the binding `name` of the Worker
 * `caller` reaches the Worker `callee`, each by FQN.
 */
type Edge = { caller: string; name: string; callee: string };

/**
 * The service bindings of the Worker `fqn` that reach Workers of the stack,
 * in binding order.
 */
const serviceEdgesOf = (stack: Declared, fqn: string): Edge[] =>
  declaredItemsOf(stack, fqn).flatMap((item) => {
    const callee = item.type === "service" ? workerNamedBy(stack, item.service) : undefined;
    return callee === undefined ? [] : [{ caller: fqn, name: item.name, callee }];
  });

/**
 * The FQNs of the Workers a root reaches, in Commit order: every Worker of
 * the stack `root` reaches through service bindings, transitively, each
 * after the Workers it binds (callees before callers; a cycle is cut where
 * it closes), and `root` last.
 *
 * @param stack - The stack's declared resources.
 * @param root - The reaching Worker's FQN.
 * @returns The Workers' FQNs, `root`'s last.
 */
export const reachedWorkersOf = (stack: Declared, root: string) => {
  const visited = new Set<string>();
  const ordered: string[] = [];
  const visit = (fqn: string) => {
    if (visited.has(fqn)) {
      return;
    }
    visited.add(fqn);
    boundWorkersOf(stack, fqn).forEach(visit);
    ordered.push(fqn);
  };
  visit(root);
  return ordered;
};

/**
 * The attributes of a Worker that an update keeps (`UPDATE` in
 * `worker.ts`), so the plan resolves an expression over them at once: a
 * resource reading only these doesn't wait on the Worker.
 */
export const WORKER_STABLES = ["workerId", "accountId"];

/**
 * The FQNs of the resources and Actions `value` waits on when they change:
 * every one it reads, except a Worker it reads only {@link WORKER_STABLES}
 * of, however the expression derives from them.
 */
const awaitedBy = (value: unknown, seen: WeakSet<object> = new WeakSet()): string[] => {
  if (!Output.isExpr(value)) {
    if (!isPlainData(value)) {
      return Object.keys(Output.upstreamAny(value));
    }
    if (seen.has(value)) {
      return [];
    }
    seen.add(value);
    return Object.values(value).flatMap((child) => awaitedBy(child, seen));
  }
  if (Output.isPropExpr(value)) {
    const stable =
      (Output.isResourceExpr(value.expr) || Output.isRefExpr(value.expr)) &&
      WORKER_STABLES.includes(String(value.identifier)) &&
      Object.values(Output.upstreamAny(value)).every(
        (resource) => resource.Type === Cloudflare.Worker.Type,
      );
    return stable ? [] : awaitedBy(value.expr, seen);
  }
  if (Output.isAllExpr(value)) {
    return value.outs.flatMap((out) => awaitedBy(out, seen));
  }
  return Output.isApplyExpr(value) ||
    Output.isEffectExpr(value) ||
    Output.isFlatMapExpr(value) ||
    Output.isNamedExpr(value)
    ? awaitedBy(value.expr, seen)
    : Object.keys(Output.upstreamAny(value));
};

/**
 * The shortest path in `graph` from `from` to `to`, both included, or
 * `undefined` when there is none.
 */
const pathIn = (graph: ReadonlyMap<string, string[]>, from: string, to: string) => {
  const paths = new Map([[from, [from]]]);
  for (const [fqn, path] of paths) {
    if (fqn === to) return path;
    for (const next of graph.get(fqn) ?? []) {
      if (!paths.has(next)) paths.set(next, [...path, next]);
    }
  }
  return undefined;
};

/**
 * Makes each root wait on the Workers it reaches by name alone: through a
 * literal, or any expression that doesn't wait on the callee, such as its
 * `workerId`. Alchemy deploys a Worker before the ones whose bindings hold
 * its `workerName` output, and plans an update for them when it changes; a
 * name orders nothing, so a root could Commit its App before a callee staged,
 * or not at all. Each root therefore waits, through {@link AWAITS_DATA}, on
 * every Worker it reaches but doesn't wait on yet. The Workers between them
 * need no order of their own, so callees may name each other. A callee that
 * itself reads the root, through whatever lies between them, can't be waited
 * on: the waits this gives the roots count too, since two roots' waits could
 * otherwise form a cycle, which Alchemy never finishes planning. It is
 * refused, unless another root waits on it and it reads only what stays the
 * same when this root changes: the App's roots Commit together, after every
 * one of them has staged.
 *
 * @param stack - The stack's declared resources, which stay as they are.
 * @returns `bindings`, the new binding rows of each root that has one, by
 *   FQN, none when the stack is refused, and `refusal`, why a root would
 *   still Commit before a Worker it reaches, or `undefined`.
 */
export const awaitNamedCallees = (stack: Declared) => {
  // What each Worker waits on when it changes, which decides what a Commit
  // misses. It has no entry for any other resource: one keeps outputs of its
  // own, such as its id, when the Worker it reads changes, so who reads those
  // doesn't wait on that Worker.
  const awaits = new Map<string, string[]>();
  // What each resource and Action refers to, which decides the waits that
  // would close a cycle.
  const refersTo = new Map<string, string[]>();
  // What each resource and Action waits on when it changes: `awaits` with
  // every resource in it, which decides whether a callee waits on a root.
  const waitsOn = new Map<string, string[]>();
  for (const resource of Object.values(stack.resources)) {
    const rows = (stack.bindings[resource.FQN] ?? []) as BindingRow[];
    const awaited = awaitedBy([resource.Props, rows]);
    waitsOn.set(resource.FQN, awaited);
    if (resource.Type === Cloudflare.Worker.Type) {
      awaits.set(resource.FQN, awaited);
    }
    refersTo.set(resource.FQN, Object.keys(Output.upstreamAny([resource.Props, rows])));
  }
  for (const action of Object.values(stack.actions ?? {})) {
    refersTo.set(action.FQN, Object.keys(Output.upstreamAny([action.Input, action.Captures])));
    waitsOn.set(action.FQN, awaitedBy([action.Input, action.Captures]));
  }
  const nameOf = (fqn: string) => stack.resources[fqn]?.LogicalId ?? fqn;
  const labelOf = (fqn: string) => {
    if (stack.resources[fqn] === undefined) return `Action ${fqn}`;
    const isWorker = stack.resources[fqn].Type === Cloudflare.Worker.Type;
    return `${isWorker ? "Worker" : "resource"} ${nameOf(fqn)}`;
  };
  const bindings: Record<string, BindingRow[]> = {};
  const refusals: string[] = [];
  for (const { deploys, roots } of componentsOf(stack)) {
    const lateOf = new Map<string, { reached: string[]; late: string[] }>();
    for (const root of deploys ? roots : []) {
      const reached = reachedWorkersOf(stack, root);
      const early = reached.filter((fqn) => pathIn(awaits, root, fqn) === undefined);
      const late = early.filter((fqn) => pathIn(refersTo, fqn, root) !== undefined);
      const awaited = early.filter((fqn) => !late.includes(fqn));
      const rows = (stack.bindings[root] ?? []) as BindingRow[];
      const last = rows.at(-1);
      if (awaited.length > 0 && last !== undefined) {
        const names = awaited.map(
          (fqn) =>
            new Output.PropExpr(Output.of(stack.resources[fqn] as never), "workerName" as never),
        );
        // It resolves to nothing, so it is never recorded and never a change.
        const wait = Output.all(...names).pipe(Output.map(() => undefined));
        // Alchemy keeps the last row of a `sid`.
        bindings[root] = [
          ...rows.slice(0, -1),
          { ...last, data: { ...last.data, [AWAITS_DATA]: wait } },
        ];
        // The next roots are checked against this wait too.
        for (const graph of [awaits, refersTo, waitsOn]) {
          graph.set(root, [...(graph.get(root) ?? []), ...awaited]);
        }
      }
      lateOf.set(root, { reached, late });
    }
    // Every root has its waits now, whichever comes first.
    for (const [root, { reached, late: unawaited }] of lateOf) {
      const late = unawaited.filter(
        (fqn) =>
          pathIn(waitsOn, fqn, root) !== undefined ||
          !roots.some((other) => other !== root && pathIn(awaits, other, fqn) !== undefined),
      );
      const edge = reached
        .filter((fqn) => !late.includes(fqn))
        .flatMap((fqn) => serviceEdgesOf(stack, fqn))
        .find(({ callee }) => late.includes(callee));
      if (edge !== undefined) {
        const [caller, callee] = [nameOf(edge.caller), nameOf(edge.callee)];
        const waitedOn = (pathIn(refersTo, edge.callee, root) ?? []).slice(1).map(labelOf);
        const remedy = waitedOn.length > 1 ? "one of those dependencies" : "that dependency";
        refusals.push(
          `Worker ${caller} binds Worker ${callee} by its name (service binding ${edge.name}), and Worker ${callee} waits on an output of ${waitedOn.join(", which waits on ")}, so their App would be Committed before a change to Worker ${callee}; remove ${remedy}`,
        );
      }
    }
  }
  // A refused stack gets no waits: they could form a cycle with what it
  // declares, and planning would never reach the refusal.
  const refusal = refusals.at(0);
  return { bindings: refusal === undefined ? bindings : {}, refusal };
};

/**
 * The Workers joined into one App by service bindings: a connected component
 * of the stack's undirected service-binding graph.
 */
export type Component = {
  /**
   * The FQNs of its Workers: when it {@link deploys}, in Commit order
   * (callees before callers, each root after the Workers it reaches, the
   * roots by logical ID), else by logical ID.
   */
  workers: string[];
  /**
   * Its roots, the Workers no other of its Workers binds, by logical ID.
   */
  roots: string[];
  /**
   * The Worker a new App is named after, whose script name it takes: the
   * single root, else the root whose logical ID sorts first; none for a
   * cycle without a root.
   */
  primary: string | undefined;
  /**
   * Whether organism deploys it as an App: its roots together reach every
   * other Worker through service bindings, so each Worker reconciles before
   * some root, and its roots Commit the App. With several, the roots
   * scheduled in a deploy meet and one Commits for all (`coordinator.ts`).
   */
  deploys: boolean;
};

/**
 * The component of the Worker `fqn`: every Worker of the stack it is joined
 * to through service bindings in either direction, transitively.
 *
 * @param stack - The stack's declared resources.
 * @param fqn - A Worker's FQN.
 * @returns The component.
 */
export const componentOf = (stack: Declared, fqn: string): Component => {
  const workers = Object.values(stack.resources).filter(
    (resource) => resource.Type === Cloudflare.Worker.Type,
  );
  const callees = new Map(workers.map((worker) => [worker.FQN, boundWorkersOf(stack, worker.FQN)]));
  const joined = new Set([fqn]);
  for (let grew = true; grew;) {
    grew = false;
    for (const [caller, bound] of callees) {
      const touches = joined.has(caller) || bound.some((callee) => joined.has(callee));
      for (const member of touches ? [caller, ...bound] : []) {
        if (!joined.has(member)) {
          joined.add(member);
          grew = true;
        }
      }
    }
  }
  const byLogicalId = [...joined].sort((a, b) =>
    (stack.resources[a]?.LogicalId ?? a).localeCompare(stack.resources[b]?.LogicalId ?? b),
  );
  const roots = byLogicalId.filter((member) =>
    [...joined].every((caller) => !(callees.get(caller) ?? []).includes(member)),
  );
  const reached = [...new Set(roots.flatMap((root) => reachedWorkersOf(stack, root)))];
  const deploys = roots.length > 0 && reached.length === joined.size;
  return {
    workers: deploys ? reached : byLogicalId,
    roots,
    primary: roots[0],
    deploys,
  };
};

/**
 * Every component of the stack's Workers, each once.
 *
 * @param stack - The stack's declared resources.
 * @returns The components.
 */
export const componentsOf = (stack: Declared) => {
  const seen = new Set<string>();
  const components: Component[] = [];
  for (const resource of Object.values(stack.resources)) {
    if (resource.Type !== Cloudflare.Worker.Type || seen.has(resource.FQN)) {
      continue;
    }
    const component = componentOf(stack, resource.FQN);
    component.workers.forEach((fqn) => seen.add(fqn));
    components.push(component);
  }
  return components;
};

/**
 * A Worker the stack's state records as a member of its own App, as its last
 * deploy left it.
 */
export type RecordedWorker = {
  fqn: string;
  logicalId: string;
  instanceId: string;
  script: string;
  /**
   * Its App's name as it recorded it; a member deployed before its App was
   * named records none.
   */
  app: string | undefined;
  /**
   * Whether it is its App's primary Worker.
   */
  primary: boolean;
  /**
   * For the Worker that Commits its App: the FQNs of every member it last
   * Committed.
   */
  members: string[];
  /**
   * Its service bindings, each with the script it reached.
   */
  services: { name: string; script: string }[];
};

/**
 * Every Worker the stack's state records as a member of its own App, read
 * afresh. A Worker whose delete is under way is no longer one.
 */
export const readRecordedWorkers = Effect.fn(function* (stack: { name: string; stage: string }) {
  return workersOf(yield* readStateRows(stack));
});

/**
 * Every resource row the stack's state records, read afresh.
 */
const readStateRows = Effect.fn(function* (stack: { name: string; stage: string }) {
  const state = yield* yield* State;
  const fqns = yield* state.list({ stack: stack.name, stage: stack.stage });
  const rows = yield* Effect.forEach(
    fqns,
    (fqn) => state.get({ stack: stack.name, stage: stack.stage, fqn }),
    { concurrency: 16 },
  );
  return rows.filter(isResourceState);
});

/**
 * A resource row of the stack's state.
 */
export type RecordedRow = Effect.Success<ReturnType<typeof readStateRows>>[number];

/**
 * The Workers of `rows` that are members of their own App.
 */
const workersOf = (rows: readonly RecordedRow[]) =>
  rows.flatMap((row): RecordedWorker[] => {
    if (row.resourceType !== Cloudflare.Worker.Type || row.status === "deleting") {
      return [];
    }
    const own = row.attr?.organism as
      | {
          app?: string | undefined;
          members?: string[] | undefined;
          primary?: boolean | undefined;
          // State from before the rename.
          anchor?: boolean | undefined;
        }
      | undefined;
    if (own === undefined) {
      return [];
    }
    return [
      {
        fqn: row.fqn,
        logicalId: row.logicalId,
        instanceId: row.instanceId,
        script: String(row.attr?.workerName),
        app: own.app,
        primary: own.primary ?? own.anchor ?? false,
        members: own.members ?? [],
        services: itemsOf((row.bindings ?? []) as BindingRow[]).flatMap((item) =>
          item.type === "service" && typeof item.service === "string"
            ? [{ name: item.name, script: item.service }]
            : [],
        ),
      },
    ];
  });

// The sweep reads the state once per command: each command declares its
// stack anew, and its plan judges against the state it began with.
const rowsByStack = new WeakMap<object, readonly RecordedRow[]>();

/**
 * The resource rows the state of `stack` recorded when the command began,
 * or none when there is no state to read.
 *
 * @param stack - The stack, whose name and stage its state is kept under.
 * @returns The rows, in state order.
 */
export const recordedRowsOf = Effect.fn(function* (stack: { name: string; stage: string }) {
  const cached = rowsByStack.get(stack);
  if (cached !== undefined) {
    return cached;
  }
  const rows = Option.isSome(yield* Effect.serviceOption(State)) ? yield* readStateRows(stack) : [];
  rowsByStack.set(stack, rows);
  return rows;
});

/**
 * The Workers the state of `stack` recorded when the command began, or none
 * when there is no state to read.
 *
 * @param stack - The stack, whose name and stage its state is kept under.
 * @returns The recorded Workers ({@link readRecordedWorkers}).
 */
export const recordedWorkersOf = Effect.fn(function* (stack: { name: string; stage: string }) {
  return workersOf(yield* recordedRowsOf(stack));
});

/**
 * The App each recorded Worker belongs to, by FQN: the name it recorded,
 * else that of the Worker that last Committed it.
 *
 * @param recorded - The recorded Workers.
 * @returns Each Worker's App, for those whose App is known.
 */
export const recordedAppsOf = (recorded: readonly RecordedWorker[]) => {
  const apps = new Map<string, string>();
  for (const worker of recorded) {
    if (worker.app !== undefined) {
      apps.set(worker.fqn, worker.app);
    }
  }
  for (const worker of recorded) {
    for (const member of worker.app === undefined ? [] : worker.members) {
      if (!apps.has(member)) {
        apps.set(member, worker.app!);
      }
    }
  }
  return apps;
};

/**
 * The service bindings between Workers that `edges` list, from `from` to
 * `to` either way, or none when they aren't joined.
 */
const pathBetween = (edges: readonly Edge[], from: string, to: string): Edge[] => {
  const via = new Map<string, Edge | undefined>([[from, undefined]]);
  for (const queue = [from]; queue.length > 0 && !via.has(to);) {
    const at = queue.shift()!;
    for (const edge of edges) {
      const next = edge.caller === at ? edge.callee : edge.callee === at ? edge.caller : undefined;
      if (next !== undefined && !via.has(next)) {
        via.set(next, edge);
        queue.push(next);
      }
    }
  }
  const path: Edge[] = [];
  for (let at = to, edge = via.get(to); edge !== undefined; edge = via.get(at)) {
    path.unshift(edge);
    at = edge.caller === at ? edge.callee : edge.caller;
  }
  return path;
};

const sameEdge = (a: Edge) => (b: Edge) =>
  a.caller === b.caller && a.name === b.name && a.callee === b.callee;

/**
 * Why the stack's service bindings would move a deployed Worker to another
 * App, or `undefined` when they keep every one in the App its state records.
 * An App's Prefix holds its Workers' data, which stays behind, so a new
 * binding joining two deployed Apps, and a removed binding or Worker
 * splitting one, are refused, naming the Workers and the binding or Worker.
 *
 * @param stack - The stack's declared resources.
 * @param recorded - The Workers its state records.
 * @returns The refusal, or `undefined`.
 */
export const regroupingRefusal = (stack: Declared, recorded: readonly RecordedWorker[]) => {
  const apps = recordedAppsOf(recorded);
  const nameOf = (fqn: string) =>
    stack.resources[fqn]?.LogicalId ??
    recorded.find((worker) => worker.fqn === fqn)?.logicalId ??
    fqn;
  const describe = (edge: Edge) => `binding ${edge.name} of Worker ${nameOf(edge.caller)}`;
  const declaredEdges = Object.values(stack.resources)
    .filter((resource) => resource.Type === Cloudflare.Worker.Type)
    .flatMap((resource) => serviceEdgesOf(stack, resource.FQN));
  const byScript = new Map(recorded.map((worker) => [worker.script, worker.fqn]));
  const recordedEdges = recorded.flatMap((worker) =>
    worker.services.flatMap(({ name, script }) => {
      const callee = byScript.get(script);
      return callee === undefined ? [] : [{ caller: worker.fqn, name, callee }];
    }),
  );
  const components = componentsOf(stack);
  for (const component of components) {
    const deployed = component.workers
      .filter((fqn) => apps.has(fqn))
      .sort((a, b) => nameOf(a).localeCompare(nameOf(b)));
    const [first] = deployed;
    const other = deployed.find((fqn) => apps.get(fqn) !== apps.get(first!));
    if (first === undefined || other === undefined) {
      continue;
    }
    const path = pathBetween(declaredEdges, first, other);
    const added = path.filter((edge) => !recordedEdges.some(sameEdge(edge)));
    return `Workers ${nameOf(first)} and ${nameOf(other)} belong to Apps ${apps.get(first)} and ${apps.get(other)}, which service ${(added.length > 0 ? added : path).map(describe).join(", ")} would join into one App; a deployed Worker can't move to another App, whose Prefix doesn't hold its data, so remove the binding`;
  }
  const componentOfWorker = new Map(
    components.flatMap((component) => component.workers.map((fqn) => [fqn, component] as const)),
  );
  const firstOfApp = new Map<string, string>();
  for (const fqn of Object.keys(stack.resources)) {
    const app = apps.get(fqn);
    const component = componentOfWorker.get(fqn);
    if (app === undefined || component === undefined) {
      continue;
    }
    const first = firstOfApp.get(app);
    if (first === undefined) {
      firstOfApp.set(app, fqn);
      continue;
    }
    if (componentOfWorker.get(first) === component) {
      continue;
    }
    const path = pathBetween(recordedEdges, first, fqn);
    const removed = path.flatMap((edge) =>
      [edge.caller, edge.callee].filter((end) => stack.resources[end] === undefined),
    );
    const cause =
      removed.length > 0
        ? `removing Worker ${[...new Set(removed)].map(nameOf).join(", ")}`
        : `removing service ${path
            .filter((edge) => !declaredEdges.some(sameEdge(edge)))
            .map(describe)
            .join(", ")}`;
    return `App ${app} would split, since Workers ${nameOf(first)} and ${nameOf(fqn)} would no longer be joined by service bindings after ${cause}; a deployed Worker can't move to another App, whose Prefix doesn't hold its data, so keep them joined`;
  }
  return undefined;
};
