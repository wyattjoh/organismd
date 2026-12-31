// Lower only moves within a component's existing App. Frozen State identifies
// Workers and logical names; the acknowledged App view identifies the physical
// class holders and continuing declarations. Neither supplies storage keys.
import { Stack } from "alchemy/Stack";
import * as Effect from "effect/Effect";
import { type BindingRow, itemsOf } from "./bindings.ts";
import { resolveKnown, UnsupportedWorkerError } from "./checks.ts";
import type { Client, CommittedWorkers } from "./client.ts";
import { componentsOf, recordedAppsOf, recordedRowsOf, recordedWorkersOf } from "./graph.ts";

const IMPLICIT = "organism:implicit-class-rename";
const EXPLICIT = "organism:class-rename";
const TRANSFER = "organism:class-transfer";
const FRESH = "organism:fresh-class-rename:";
const freshTag = (from: string, to: string) => FRESH + JSON.stringify([from, to]);
const CAPABILITY =
  "Durable Object moves require a daemon advertising workerdDurableObjectMoves at GET /status";

type Move = { from: string; to: string; fromScript?: string; tag: string };
type Replacement = { fqn: string; rows: readonly BindingRow[]; script: string | undefined };

const sameEdge = (a: Move, b: Move) =>
  a.from === b.from && a.to === b.to && a.fromScript === b.fromScript;

const classBindings = (worker: CommittedWorkers["workers"][number] | undefined) =>
  new Map(
    worker?.config.durable_objects?.bindings?.map(({ name, class_name }) => [name, class_name]),
  );

const movesOf = (worker: CommittedWorkers["workers"][number] | undefined): Move[] =>
  (worker?.config.migrations ?? []).flatMap((step) => [
    ...(step.renamed_classes ?? []).map(({ from, to }) => ({
      from,
      to,
      tag: step.tag ?? EXPLICIT,
    })),
    ...(step.transferred_classes ?? []).map(({ from_script, from, to }) => ({
      fromScript: from_script,
      from,
      to,
      tag: step.tag ?? TRANSFER,
    })),
  ]);

/**
 * Encode deterministic native migration steps, without carrying any storage key.
 * The implicit tag lets a later build distinguish a continuing inference from
 * an explicit rename whose declaration the user has now removed.
 */
export const moveSteps = (moves: readonly Move[]) =>
  moves.map(({ tag, from, to, fromScript }) =>
    tag.startsWith(FRESH)
      ? { tag }
      : fromScript === undefined
        ? { tag, renamed_classes: [{ from, to }] }
        : { tag, transferred_classes: [{ from_script: fromScript, from, to }] },
  );

/**
 * Return the classes this candidate moves away from a Worker, not retirements.
 */
export const movedFrom = (
  plan: ReadonlyMap<string, readonly Move[]>,
  fqn: string,
  script: string | undefined,
) =>
  [...plan].flatMap(([target, moves]) =>
    moves.flatMap((move) =>
      !move.tag.startsWith(FRESH) &&
      (move.fromScript === undefined ? target === fqn : move.fromScript === script)
        ? [move.from]
        : [],
    ),
  );

const refuse = (fqn: string, reason: string) =>
  Effect.fail(new UnsupportedWorkerError({ message: `Organism: Worker ${fqn}: ${reason}` }));

/**
 * Freeze membership and the daemon's acknowledged class views for one command.
 * Sweep even Workers Alchemy skips during read/diff because of unresolved
 * props. At reconcile, substitute that Worker's resolved bindings and verify
 * again before staging, without consulting State changed by another member.
 */
export const planClassMoves = Effect.fn(function* (client: Client, supported: boolean) {
  const stack = yield* Stack;
  const recorded = yield* recordedWorkersOf(stack);
  const byFqn = new Map(recorded.map((worker) => [worker.fqn, worker]));
  const apps = recordedAppsOf(recorded);
  const persisted = new Map((yield* recordedRowsOf(stack)).map((row) => [row.fqn, row.attr]));
  const components = yield* Effect.forEach(componentsOf(stack), (component) =>
    Effect.gen(function* () {
      const members = yield* Effect.forEach(component.workers, (fqn) =>
        Effect.gen(function* () {
          const resource = stack.resources[fqn]!;
          const name = yield* resolveKnown(
            (resource.Props as { name?: unknown } | undefined)?.name,
          );
          // A first reconcile can publish a Commit before Alchemy records
          // membership. Its precreate row can still pin the destination.
          const rowName = persisted.get(fqn)?.workerName;
          const previousScript =
            byFqn.get(fqn)?.script ?? (typeof rowName === "string" ? rowName : undefined);
          return {
            fqn,
            script: previousScript ?? (typeof name === "string" ? name : undefined),
            unresolvedName:
              previousScript === undefined && name !== undefined && typeof name !== "string",
            rows: (yield* resolveKnown(stack.bindings[fqn] ?? [])) as BindingRow[],
          };
        }),
      );
      const names = new Set(component.workers.flatMap((fqn) => apps.get(fqn) ?? []));
      const app = component.deploys && names.size === 1 ? [...names][0] : undefined;
      const hasClasses = members.some(({ rows }) =>
        itemsOf(rows).some((item) => item.type === "durable_object_namespace"),
      );
      const snapshot =
        hasClasses && app !== undefined ? yield* client.committedWorkers(app) : undefined;
      const local =
        app === undefined ? [] : recorded.filter((worker) => apps.get(worker.fqn) === app);
      const creator = local.some(
        ({ fqn, instanceId }) =>
          snapshot?.owner === `alchemy:${stack.name}/${stack.stage}/${fqn}/${instanceId}`,
      );
      const scope = snapshot?.managedBy;
      // The App outlives its original primary Worker. After that State row is gone,
      // the daemon's Stack claim and a surviving acknowledged member still
      // tie this component to the current App for exact replay only. They
      // don't establish continuity across App deletion and recreation.
      const continuingMember = members.some(
        ({ fqn, script }) =>
          apps.get(fqn) === app && snapshot?.workers.some((worker) => worker.script === script),
      );
      const owned =
        scope == null
          ? creator
          : scope.stack === stack.name &&
            scope.stage === stack.stage &&
            (creator || continuingMember);
      return {
        members,
        app,
        local,
        snapshot: supported && owned ? snapshot : undefined,
        replayOnly: !creator,
        reported: snapshot,
      };
    }),
  );

  const plan = Effect.fn(function* (replacement?: Replacement) {
    const result = new Map<string, Move[]>();
    for (const { members, app, local, snapshot, replayOnly, reported } of components) {
      if (replacement !== undefined && !members.some((member) => member.fqn === replacement.fqn))
        continue;
      const candidate = members.map((member) => {
        const { fqn, rows, script } = member.fqn === replacement?.fqn ? replacement : member;
        const items = itemsOf(rows).filter((item) => item.type === "durable_object_namespace");
        const classes = new Set(items.map((item) => item.className ?? item.name));
        return { fqn, script, items, classes, unresolvedName: member.unresolvedName };
      });
      const held = (script: string | undefined, className: string) =>
        snapshot?.durableObjectClasses.some(
          (id) => id.script === script && id.className === className,
        ) ?? false;
      const claimed = new Map<string, string>();
      for (const { fqn, script, items, classes, unresolvedName } of candidate) {
        const worker = snapshot?.workers.find((worker) => worker.script === script);
        const reportedWorker = reported?.workers.find((worker) => worker.script === script);
        const reportedMoves = movesOf(reportedWorker);
        if (!supported && reportedMoves.length > 0) {
          return yield* refuse(fqn, CAPABILITY);
        }
        if (
          snapshot === undefined &&
          reportedMoves.some((move) => move.tag === IMPLICIT && classes.has(move.to))
        ) {
          return yield* refuse(fqn, "cannot verify its App's acknowledged Durable Object rename");
        }
        const bindings = classBindings(worker);
        const previous = persisted.get(fqn);
        const own = previous?.organism as
          | { classBindings?: Record<string, string>; retiredClasses?: string[] }
          | undefined;
        const before = new Set([
          ...Object.keys(previous?.durableObjectNamespaces ?? {}),
          ...(own?.retiredClasses ?? []),
        ]);
        // Use State only to detect changes that must fail closed if the
        // daemon cannot provide the currently acknowledged Commit.
        const oldClass = (name: string) =>
          snapshot !== undefined
            ? bindings.get(name)
            : (own?.classBindings?.[name] ??
              (own?.classBindings === undefined && before.has(name) ? name : undefined));
        const moves = new Map<string, Move>();
        const acknowledged = movesOf(worker);
        for (const item of items) {
          const to = item.className ?? item.name;
          const old = oldClass(item.name);
          const inferred =
            old !== undefined &&
            old !== to &&
            !classes.has(old) &&
            (typeof to !== "string" ||
              !(snapshot === undefined ? before.has(to) : held(script, to)))
              ? old
              : undefined;
          const transfer = item.transferredFrom;
          const rename = item.renamedFrom;
          const hosts =
            transfer === undefined ? [] : Array.isArray(transfer) ? transfer : [transfer];
          const continuing = acknowledged.find(
            (move) => move.tag === IMPLICIT && move.to === to && bindings.get(item.name) === to,
          );
          if (
            hosts.length === 0 &&
            rename === undefined &&
            inferred === undefined &&
            continuing === undefined
          )
            continue;
          if (
            typeof to !== "string" ||
            to === "" ||
            (rename !== undefined && (typeof rename !== "string" || rename === "")) ||
            !hosts.every((host): host is string => typeof host === "string" && host !== "")
          ) {
            return yield* refuse(
              fqn,
              `Durable Object binding ${item.name} has an unresolved or invalid move`,
            );
          }
          if (
            (hosts.length > 0 &&
              (rename !== undefined || inferred !== undefined || continuing !== undefined)) ||
            (rename !== undefined && inferred !== undefined && rename !== inferred)
          ) {
            return yield* refuse(
              fqn,
              `Durable Object class ${to} has conflicting rename or transfer declarations`,
            );
          }
          if (!supported) return yield* refuse(fqn, CAPABILITY);
          if (unresolvedName)
            return yield* refuse(
              fqn,
              `Durable Object class ${to} has an unresolved destination Worker name`,
            );
          if (
            hosts.length === 0 &&
            rename !== undefined &&
            rename !== to &&
            inferred === undefined
          ) {
            const tag = freshTag(rename, to);
            // Preserve an inert hint only for a known fresh Worker or the
            // exact marker in its current Commit. Never infer it from a
            // missing holder, which could be a lost or detached move.
            if (
              (app === undefined && previous === undefined && !classes.has(rename)) ||
              (worker?.config.migrations?.some((step) => step.tag === tag) &&
                held(script, to) &&
                !held(script, rename) &&
                !classes.has(rename))
            ) {
              const prior = moves.get(to);
              if (prior !== undefined && prior.tag !== tag) {
                return yield* refuse(
                  fqn,
                  `Durable Object class ${to} has conflicting move declarations`,
                );
              }
              moves.set(to, { from: rename, to, tag });
              continue;
            }
          }
          if (snapshot === undefined) {
            return yield* refuse(
              fqn,
              `Durable Object class ${to} cannot verify a source in its existing App`,
            );
          }
          let move: Move;
          if (hosts.length > 0) {
            // Stock Alchemy normalizes Worker references to logical IDs. A
            // foreign ID can collide with an acknowledged local physical name.
            if (
              components.some((other) =>
                other.members.some(
                  (member) =>
                    !members.some(({ fqn }) => fqn === member.fqn) &&
                    (hosts.includes(stack.resources[member.fqn]!.LogicalId) ||
                      (member.script !== undefined && hosts.includes(member.script))),
                ),
              )
            ) {
              return yield* refuse(
                fqn,
                `Durable Object class ${to} cannot resolve a same-App source: a host names a Worker outside the component`,
              );
            }
            const possible = new Set([
              ...snapshot.durableObjectClasses
                .filter((id) => id.className === to)
                .map((id) => id.script),
              ...acknowledged.flatMap((edge) =>
                edge.fromScript !== undefined && edge.from === to && edge.to === to
                  ? [edge.fromScript]
                  : [],
              ),
            ]);
            const logicalMatches = local.filter((row) => hosts.includes(row.logicalId));
            const acknowledgedAliases = logicalMatches.filter((row) =>
              snapshot.workers.some((worker) => worker.script === row.script),
            );
            const replayAlias = (source: string) =>
              acknowledged.some(
                (edge) =>
                  edge.fromScript === source &&
                  edge.from === to &&
                  edge.to === to &&
                  hosts.some(
                    (host) =>
                      edge.tag === `${TRANSFER}:${host}` &&
                      !logicalMatches.some(
                        (row) => row.logicalId === host && row.script !== source,
                      ),
                  ),
              );
            const matches = [...possible].filter(
              (source) =>
                hosts.includes(source) ||
                acknowledgedAliases.some((row) => row.script === source) ||
                replayAlias(source),
            );
            if (matches.length !== 1) {
              return yield* refuse(
                fqn,
                `Durable Object class ${to} cannot resolve a same-App source uniquely for its transfer`,
              );
            }
            const source = matches[0]!;
            if (
              local.some(
                (row) =>
                  row.script === source &&
                  stack.resources[row.fqn] !== undefined &&
                  !members.some((member) => member.fqn === row.fqn),
              )
            ) {
              return yield* refuse(
                fqn,
                `Durable Object source ${source} is outside the destination's component`,
              );
            }
            const previousEdge = acknowledged.find(
              (edge) => edge.fromScript === source && edge.from === to && edge.to === to,
            );
            const aliases = acknowledgedAliases
              .filter((row) => row.script === source)
              .map((row) => row.logicalId)
              .sort();
            const tag =
              previousEdge?.tag ?? (aliases.length === 0 ? TRANSFER : `${TRANSFER}:${aliases[0]}`);
            move = { from: to, to, fromScript: source, tag };
          } else {
            move =
              continuing !== undefined && rename === undefined && inferred === undefined
                ? continuing
                : {
                    from: rename ?? inferred!,
                    to,
                    tag: rename === undefined ? IMPLICIT : EXPLICIT,
                  };
          }
          const sourceScript = move.fromScript ?? script;
          if (
            sourceScript === undefined ||
            (move.fromScript !== undefined && sourceScript === script) ||
            (move.fromScript === undefined && move.from === move.to)
          ) {
            return yield* refuse(
              fqn,
              `Durable Object class ${to} cannot move from itself or an unresolved Worker`,
            );
          }
          if (
            candidate.some(
              (member) => member.script === sourceScript && member.classes.has(move.from),
            )
          ) {
            return yield* refuse(
              fqn,
              `Durable Object class ${move.from} in Worker ${sourceScript} is still live`,
            );
          }
          if (
            candidate.some(
              (member) =>
                (member.script === sourceScript &&
                  [...member.classes].some((name) => typeof name !== "string")) ||
                (member.unresolvedName && member.classes.has(move.from)),
            )
          ) {
            return yield* refuse(
              fqn,
              `cannot verify that Durable Object source ${move.from} is no longer live`,
            );
          }
          const replay = acknowledged.some((edge) => sameEdge(edge, move));
          if (replayOnly && !replay) {
            return yield* refuse(
              fqn,
              `Durable Object class ${to} cannot verify a source in its existing App without matching its recorded creator`,
            );
          }
          if (held(sourceScript, move.from) !== !replay || held(script, to) !== replay) {
            return yield* refuse(
              fqn,
              `Durable Object move to ${to} conflicts with its App's acknowledged class holders (unrecorded source or occupied target)`,
            );
          }
          const prior = moves.get(to);
          if (prior !== undefined && (!sameEdge(prior, move) || prior.tag !== move.tag)) {
            return yield* refuse(
              fqn,
              `Durable Object class ${to} has conflicting move declarations`,
            );
          }
          const key = JSON.stringify([sourceScript, move.from]);
          const target = JSON.stringify([fqn, to]);
          if (claimed.has(key) && claimed.get(key) !== target) {
            return yield* refuse(
              fqn,
              `Durable Object source ${move.from} in Worker ${sourceScript} is claimed twice`,
            );
          }
          claimed.set(key, target);
          moves.set(to, move);
        }
        result.set(
          fqn,
          [...moves.values()].sort((a, b) => a.to.localeCompare(b.to)),
        );
      }
    }
    return result;
  });
  const planned = yield* plan();
  return { planned, resolved: plan };
});
