// PROTOTYPE: the public, redacted shape of organismd's `GET /status`
// (src/supervisor/status.rs). Decoding drops every field not declared here,
// so an App's `env`, `owner` and `managedBy` never leave the Worker.
import * as Schema from "effect/Schema";

/**
 * What celld's own `GET /state` reports about one Node.
 */
export const CelldView = Schema.Struct({
  ownedCells: Schema.NullOr(Schema.Number),
  rssBytes: Schema.NullOr(Schema.Number),
  version: Schema.NullOr(Schema.String),
  error: Schema.NullOr(Schema.String),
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
 * One App as the public console shows it.
 */
export const AppStatus = Schema.Struct({
  name: Schema.String,
  hosts: Schema.Array(Schema.String),
  memoryMb: Schema.optionalKey(Schema.Number),
  placementWeight: Schema.optionalKey(Schema.Number),
  deleting: Schema.Boolean,
  cleanupError: Schema.NullOr(Schema.String),
  nextCleanupRetry: Schema.NullOr(Schema.Number),
  cleanupRetryRemainingMs: Schema.NullOr(Schema.Number),
  version: Schema.NullOr(Schema.String),
  nodes: Schema.Array(NodeView),
  converged: Schema.Boolean,
});

/**
 * A Host more than one live App claims, and the App Ingress routes it to.
 */
export const HostConflict = Schema.Struct({
  host: Schema.String,
  apps: Schema.Array(Schema.String),
  winner: Schema.String,
});

/**
 * The whole Organism at a glance.
 */
export const Status = Schema.Struct({
  id: Schema.String,
  apps: Schema.Array(AppStatus),
  hostConflicts: Schema.Array(HostConflict),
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
 * Decoded type of {@link HostConflict}.
 */
export type HostConflict = typeof HostConflict.Type;

/**
 * How healthy an App looks at a glance.
 */
export type Health = "healthy" | "rolling" | "degraded" | "down" | "deleting" | "empty";

/**
 * Collapses an App's Nodes and convergence into one {@link Health}.
 */
export const appHealth = (app: AppStatus): Health => {
  if (app.deleting) return "deleting";
  if (app.version === null) return "empty";
  const healthy = app.nodes.filter((node) => node.healthy).length;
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
