// The public, redacted shape of organismd's `GET /status`
// (src/supervisor/status.rs). Decoding drops every field not declared here,
// so an App's `env`, `owner` and `managedBy` never leave the Worker.
import * as Schema from "effect/Schema";
import * as SchemaTransformation from "effect/SchemaTransformation";

/**
 * A figure the sampler hasn't produced yet.
 */
const optionalFigure = <S extends Schema.Top>(schema: S) =>
  Schema.optionalKey(Schema.NullOr(schema));

/**
 * What organismd's own cgroup sampler reports about one Instance: memory in
 * use and its peak, OOM kills, and CPU in percent of one core. `null` on the
 * Instance under `limits.mode none`.
 */
export const CgroupView = Schema.Struct({
  memoryCurrentBytes: optionalFigure(Schema.Number),
  memoryPeakBytes: optionalFigure(Schema.Number),
  oomKills: optionalFigure(Schema.Number),
  cpuPercent: optionalFigure(Schema.Number),
});

/**
 * A restart backoff organismd is waiting out for a crashed Instance.
 */
export const BackoffView = Schema.Struct({
  delayMs: Schema.Number,
  remainingMs: Schema.Number,
});

/**
 * What organismd's own `GET /ready` probe and process supervision say about
 * an Instance.
 */
export const InstanceHealth = Schema.Literals([
  "ready",
  "starting",
  "not ready",
  "backoff",
  "exited",
]);

/**
 * Decoded type of {@link InstanceHealth}.
 */
export type InstanceHealth = typeof InstanceHealth.Type;

/**
 * One workerd process (Instance) of an App.
 */
export const InstanceView = Schema.Struct({
  name: Schema.String,
  id: Schema.String,
  pid: Schema.Number,
  publicPort: Schema.Number,
  running: Schema.Boolean,
  ready: Schema.Boolean,
  health: InstanceHealth,
  version: Schema.String,
  exitCode: Schema.NullOr(Schema.Number),
  exitReason: Schema.optionalKey(Schema.String),
  error: Schema.NullOr(Schema.String),
  restarts: Schema.Number,
  /** The Instance's Ceiling; `null` under `limits.mode none`. */
  memoryMb: Schema.NullOr(Schema.Number),
  cgroup: Schema.NullOr(CgroupView),
  uptimeSeconds: Schema.NullOr(Schema.Number),
  backoff: Schema.NullOr(BackoffView),
});

/**
 * The part a Worker plays in its App's last Commit: its primary Worker, which Hosts
 * naming no Worker reach, another member, or the generated router
 * (`organism-router`). organismd before the rename calls the primary Worker
 * the `anchor`.
 */
export const WorkerRole = Schema.Literals(["primary", "member", "router", "anchor"]).pipe(
  Schema.decodeTo(
    Schema.Literals(["primary", "member", "router"]),
    SchemaTransformation.transform({
      decode: (role) => (role === "anchor" ? "primary" : role),
      encode: (role) => role,
    }),
  ),
);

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
  /** Its own Tailscale Service; without a tailnet node it has no `url`. */
  service: Schema.optional(Schema.Struct({ url: Schema.optional(Schema.NullOr(Schema.String)) })),
  /** Its public hostnames. */
  public: Schema.optional(Schema.Struct({ hostnames: Schema.Array(Schema.String) })),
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
 * other than the primary Worker may leave the App's Version unchanged.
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
  /** Whether the App's requests are recorded; absent from an older organismd. */
  recordRequests: Schema.optionalKey(Schema.Boolean),
  /**
   * What the App stored when last measured, `measuredAt` in Unix milliseconds;
   * absent until measured, and from an older organismd.
   */
  storageUse: Schema.optionalKey(
    Schema.Struct({ bytes: Schema.Number, measuredAt: Schema.Number }),
  ),
  /** The App's storage warning limit; absent without one. */
  storageWarnAtMb: Schema.optionalKey(Schema.Number),
  /** Whether the last measured use is above it; absent when it isn't. */
  storageWarning: Schema.optionalKey(Schema.Boolean),
  /** Whether deleting the App is refused; absent when it isn't. */
  protect: Schema.optionalKey(Schema.Boolean),
  deleting: Schema.Boolean,
  cleanupError: Schema.NullOr(Schema.String),
  nextCleanupRetry: Schema.NullOr(Schema.Number),
  cleanupRetryRemainingMs: Schema.NullOr(Schema.Number),
  version: Schema.NullOr(Schema.String),
  workers: Schema.Array(WorkerView),
  instances: Schema.Array(InstanceView),
  instanceHealth: Schema.Struct({ ready: Schema.Number, total: Schema.Number }),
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
 * Decoded type of {@link InstanceView}.
 */
export type InstanceView = typeof InstanceView.Type;

/**
 * How healthy an App looks at a glance.
 */
export type Health = "healthy" | "rolling" | "degraded" | "down" | "deleting" | "empty";

/**
 * Counts an App's ready Instances.
 */
export const readyInstances = (app: AppStatus): number => app.instanceHealth.ready;

/**
 * Collapses an App's Instances and convergence into one {@link Health}.
 */
export const appHealth = (app: AppStatus): Health => {
  if (app.deleting) return "deleting";
  if (app.version === null) return "empty";
  const ready = readyInstances(app);
  if (ready === 0) return "down";
  if (ready < app.instances.length) return "degraded";
  if (!app.converged) return "rolling";
  return "healthy";
};

/**
 * Whether an Instance was killed for exceeding its Ceiling: an OOM exit, or
 * any OOM kill its cgroup counted.
 */
export const oomKilled = (instance: InstanceView): boolean =>
  instance.exitReason === "oom" || (instance.cgroup?.oomKills ?? 0) > 0;
