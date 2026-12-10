// The public, redacted shape of organismd's `GET /status`
// (src/supervisor/status.rs). Decoding drops every field not declared here,
// so an App's `env`, `owner` and `managedBy` never leave the Worker.
import * as Schema from "effect/Schema";

/**
 * A figure an older organismd leaves out and an unreadable celld state nulls.
 */
const optionalFigure = <S extends Schema.Top>(schema: S) =>
  Schema.optionalKey(Schema.NullOr(schema));

/**
 * Where a paged cell's background hydration stands: still filling, holding
 * its whole cut, off for the Node (`CELLD_LTX_HYDRATE_MBPS` `0`), given up
 * by celld, or closed with the cell before its fill finished.
 */
export const HydrationStatus = Schema.Literals([
  "hydrating",
  "complete",
  "disabled",
  "stopped",
  "closed",
]);

/**
 * Decoded type of {@link HydrationStatus}.
 */
export type HydrationStatus = typeof HydrationStatus.Type;

/**
 * One cell a Node restored paged, as organismd reads it from celld's lines:
 * when the restore started (Unix ms), the storage objects and bytes its plan
 * maps, the Node's hydration rate in MiB/s, celld's summary once the cell
 * holds its whole cut, and the allocated share of the cell's sparse file
 * (`null` when organismd can't stat it; an older organismd leaves it out).
 */
export const CellHydration = Schema.Struct({
  cell: Schema.String,
  status: HydrationStatus,
  startedAt: Schema.Number,
  restoreObjects: Schema.Number,
  restoreBytes: Schema.Number,
  rateMbps: Schema.Number,
  completed: Schema.NullOr(
    Schema.Struct({
      pages: Schema.Number,
      faults: Schema.Number,
      steps: Schema.Number,
      elapsedMs: Schema.Number,
    }),
  ),
  loadedRatio: optionalFigure(Schema.Number),
});

/**
 * Decoded type of {@link CellHydration}.
 */
export type CellHydration = typeof CellHydration.Type;

/**
 * What celld's own `GET /state` reports about one Node: memory in use (RSS
 * less allocator slack, what celld sheds on against the Node's `memoryMb`),
 * CPU in percent of one core, pressure, the shed reason while shedding, and
 * the cells and requests still warming up; and its paged cells' hydration,
 * which an older organismd leaves out.
 */
export const CelldView = Schema.Struct({
  ownedCells: Schema.NullOr(Schema.Number),
  rssBytes: Schema.NullOr(Schema.Number),
  inUseBytes: optionalFigure(Schema.Number),
  cpuPercent: optionalFigure(Schema.Number),
  pressured: optionalFigure(Schema.Boolean),
  memoryHeadroom: optionalFigure(Schema.Boolean),
  shedding: optionalFigure(Schema.String),
  restoring: optionalFigure(Schema.Number),
  activating: optionalFigure(Schema.Number),
  capacityWaiting: optionalFigure(Schema.Number),
  version: Schema.NullOr(Schema.String),
  error: Schema.NullOr(Schema.String),
  hydration: Schema.optionalKey(Schema.Array(CellHydration)),
});

/**
 * A restart backoff organismd is waiting out for a crashed Node.
 */
export const BackoffView = Schema.Struct({
  delayMs: Schema.Number,
  remainingMs: Schema.Number,
});

/**
 * One celld process in an App's Fleet.
 */
export const NodeView = Schema.Struct({
  name: Schema.String,
  id: Schema.String,
  pid: Schema.Number,
  publicPort: Schema.Number,
  internalPort: Schema.NullOr(Schema.Number),
  running: Schema.Boolean,
  healthy: Schema.Boolean,
  exitCode: Schema.NullOr(Schema.Number),
  error: Schema.NullOr(Schema.String),
  restarts: Schema.Number,
  memoryMb: Schema.NullOr(Schema.Number),
  placementWeight: Schema.NullOr(Schema.Number),
  uptimeSeconds: Schema.NullOr(Schema.Number),
  backoff: Schema.NullOr(BackoffView),
  celld: Schema.optionalKey(CelldView),
});

/**
 * The part a Worker plays in its App's last Commit: its anchor, which Hosts
 * naming no Worker reach, another member, or the generated router
 * (`organism-router`).
 */
export const WorkerRole = Schema.Literals(["anchor", "member", "router"]);

/**
 * Decoded type of {@link WorkerRole}.
 */
export type WorkerRole = typeof WorkerRole.Type;

/**
 * One Worker of an App's last Commit, as the App's view lists it.
 */
export const WorkerView = Schema.Struct({
  role: WorkerRole,
  script: Schema.String,
  artifact: Schema.String,
  access: Schema.optional(
    Schema.Struct({
      mode: Schema.Literal("tailnet"),
      policyCount: Schema.Number,
      digest: Schema.String,
    }),
  ),
});

/**
 * Decoded type of {@link WorkerView}.
 */
export type WorkerView = typeof WorkerView.Type;

/**
 * The Artifact ids of an App's Workers, in deploy order: what tells one
 * Commit's Workers from another's, since a Commit changing only a member
 * other than the anchor may leave the App's Version unchanged.
 *
 * @param workers - Workers in deploy order.
 * @returns Their Artifact ids.
 */
export const workerArtifacts = (workers: readonly Pick<WorkerView, "artifact">[]): string[] =>
  workers.map((worker) => worker.artifact);

/**
 * Whether two lists of an App's Workers hold the same Artifacts in the same
 * deploy order, so they come from the same Commit.
 *
 * @param workers - One list of Workers.
 * @param listed - The other, such as the App's status view lists.
 * @returns Whether their Artifacts match.
 */
export const sameArtifacts = (
  workers: readonly Pick<WorkerView, "artifact">[],
  listed: readonly Pick<WorkerView, "artifact">[],
): boolean =>
  workers.length === listed.length &&
  workers.every((worker, index) => worker.artifact === listed[index]?.artifact);

/**
 * One App as the public console shows it.
 */
export const AppStatus = Schema.Struct({
  name: Schema.String,
  memoryMb: Schema.optionalKey(Schema.Number),
  placementWeight: Schema.optionalKey(Schema.Number),
  deleting: Schema.Boolean,
  cleanupError: Schema.NullOr(Schema.String),
  nextCleanupRetry: Schema.NullOr(Schema.Number),
  cleanupRetryRemainingMs: Schema.NullOr(Schema.Number),
  version: Schema.NullOr(Schema.String),
  workers: Schema.Array(WorkerView),
  nodes: Schema.Array(NodeView),
  converged: Schema.Boolean,
});

/**
 * The whole Organism at a glance.
 */
export const Status = Schema.Struct({
  id: Schema.String,
  apps: Schema.Array(AppStatus),
});

/**
 * Decoded type of {@link Status}.
 */
export type Status = typeof Status.Type;

/**
 * Decoded type of {@link AppStatus}.
 */
export type AppStatus = typeof AppStatus.Type;

/**
 * Decoded type of {@link NodeView}.
 */
export type NodeView = typeof NodeView.Type;

/**
 * How healthy an App looks at a glance.
 */
export type Health = "healthy" | "rolling" | "degraded" | "down" | "deleting" | "empty";

/**
 * Counts an App's healthy Nodes.
 */
export const healthyNodes = (app: AppStatus): number =>
  app.nodes.filter((node) => node.healthy).length;

/**
 * Collapses an App's Nodes and convergence into one {@link Health}.
 */
export const appHealth = (app: AppStatus): Health => {
  if (app.deleting) return "deleting";
  if (app.version === null) return "empty";
  const healthy = healthyNodes(app);
  if (healthy === 0) return "down";
  if (healthy < app.nodes.length) return "degraded";
  if (!app.converged) return "rolling";
  return "healthy";
};

/**
 * How healthy a Node looks at a glance.
 */
export type NodeHealth = "healthy" | "starting" | "backoff" | "exited" | "unreachable";

/**
 * Collapses a Node's process and celld state into one {@link NodeHealth}.
 */
export const nodeHealth = (node: NodeView): NodeHealth => {
  if (node.backoff !== null) return "backoff";
  if (!node.running) return "exited";
  if (node.celld?.error) return "unreachable";
  if (!node.healthy) return "starting";
  return "healthy";
};
