// The public shape of an App's committed config: what organismd's
// `GET /apps/{name}/workers` returns from each Worker's Artifact of the App's
// last Commit, projected so var and secret values never leave the Worker. The
// public view carries their names only.
import * as Schema from "effect/Schema";
import { WorkerRole, WorkerView } from "./status.ts";

/**
 * A KV, D1 or R2 binding: the name the Worker reads and the resource it names.
 */
export const DataBinding = Schema.Struct({
  binding: Schema.String,
  resource: Schema.String,
});

/**
 * A Queue consumer, in celld's `queues.consumers` shape.
 */
export const QueueConsumer = Schema.Struct({
  queue: Schema.String,
  max_batch_size: Schema.optionalKey(Schema.Number),
  max_retries: Schema.optionalKey(Schema.Number),
  dead_letter_queue: Schema.optionalKey(Schema.String),
});

/**
 * A Durable Object namespace binding; its class is always the App's own.
 */
export const DurableObjectBinding = Schema.Struct({
  name: Schema.String,
  class_name: Schema.String,
});

/**
 * A container-backed Durable Object class, in celld's `containers` shape.
 */
export const ContainerEntry = Schema.Struct({
  class_name: Schema.String,
  image: Schema.String,
  instance_type: Schema.String,
  max_instances: Schema.Number,
});

/**
 * A service binding: the name the Worker reads, the script it reaches and,
 * when it calls a named export, that entrypoint.
 */
export const ServiceBinding = Schema.Struct({
  binding: Schema.String,
  service: Schema.String,
  entrypoint: Schema.optionalKey(Schema.String),
});

/**
 * What the console may show of an App's committed config.
 */
export const AppConfig = Schema.Struct({
  app: Schema.String,
  version: Schema.String,
  artifact: Schema.String,
  kv: Schema.Array(DataBinding),
  d1: Schema.Array(DataBinding),
  r2: Schema.Array(DataBinding),
  producers: Schema.Array(DataBinding),
  consumers: Schema.Array(QueueConsumer),
  durableObjects: Schema.Array(DurableObjectBinding),
  services: Schema.Array(ServiceBinding),
  containers: Schema.Array(ContainerEntry),
  migrations: Schema.Array(Schema.String),
  crons: Schema.Array(Schema.String),
  assets: Schema.NullOr(Schema.Struct({ binding: Schema.String })),
  vars: Schema.Array(Schema.String),
  json: Schema.Array(Schema.String),
  secrets: Schema.Array(Schema.String),
});

/**
 * Decoded type of {@link AppConfig}.
 */
export type AppConfig = typeof AppConfig.Type;

/**
 * One Worker of an App's last Commit with what the console may show of its
 * config.
 */
export const WorkerConfig = Schema.Struct({
  role: WorkerRole,
  script: Schema.String,
  alias: WorkerView.fields.alias,
  artifact: Schema.String,
  config: AppConfig,
});

/**
 * Decoded type of {@link WorkerConfig}.
 */
export type WorkerConfig = typeof WorkerConfig.Type;

/**
 * What the console may show of every Worker of an App's last Commit, in
 * deploy order. A single-Worker App has one, its Primary Worker.
 */
export const AppWorkers = Schema.Struct({
  app: Schema.String,
  version: Schema.String,
  workers: Schema.Array(WorkerConfig),
});

/**
 * Decoded type of {@link AppWorkers}.
 */
export type AppWorkers = typeof AppWorkers.Type;

/**
 * organismd's `GET /apps/{name}/workers` body: every Worker of the App's
 * last Commit in deploy order, each with its Artifact's raw `config`.
 * `workers` is empty before the App's first Commit, or once it adopted a
 * Version celld served without one.
 */
export const CommittedWorkers = Schema.Struct({
  app: Schema.String,
  version: Schema.NullOr(Schema.String),
  workers: Schema.Array(
    Schema.Struct({
      role: WorkerRole,
      script: Schema.String,
      alias: WorkerView.fields.alias,
      artifact: Schema.String,
      config: Schema.Record(Schema.String, Schema.Unknown),
    }),
  ),
});

/**
 * Decoded type of {@link CommittedWorkers}.
 */
export type CommittedWorkers = typeof CommittedWorkers.Type;

const RESERVED_PREFIX = "__ORGANISM_";
const JSON_VAR_PREFIX = `${RESERVED_PREFIX}JSON_`;
const SECRET_NAMES_VAR = `${RESERVED_PREFIX}SECRET_NAMES`;

type Raw = Record<string, any>;

/**
 * Projects a raw Artifact `config` (celld's `wrangler.json` keys) onto
 * {@link AppConfig}, keeping names and dropping every var value.
 */
export const publicConfig = (
  app: string,
  version: string,
  artifact: string,
  config: Raw,
): AppConfig => {
  const vars: Record<string, string> = config.vars ?? {};
  const names = Object.keys(vars);
  return {
    app,
    version,
    artifact,
    kv: (config.kv_namespaces ?? []).map((e: Raw) => ({ binding: e.binding, resource: e.id })),
    d1: (config.d1_databases ?? []).map((e: Raw) => ({
      binding: e.binding,
      resource: e.database_name,
    })),
    r2: (config.r2_buckets ?? []).map((e: Raw) => ({
      binding: e.binding,
      resource: e.bucket_name,
    })),
    producers: (config.queues?.producers ?? []).map((e: Raw) => ({
      binding: e.binding,
      resource: e.queue,
    })),
    consumers: config.queues?.consumers ?? [],
    durableObjects: config.durable_objects?.bindings ?? [],
    services: (config.services ?? []).map((e: Raw) => ({
      binding: e.binding,
      service: e.service,
      ...(e.entrypoint === undefined ? {} : { entrypoint: e.entrypoint }),
    })),
    containers: config.containers ?? [],
    migrations: (config.migrations ?? []).map((m: Raw) => m.tag),
    crons: config.triggers?.crons ?? [],
    assets: config.assets ? { binding: config.assets.binding ?? "ASSETS" } : null,
    vars: names.filter((name) => !name.startsWith(RESERVED_PREFIX)),
    json: names
      .filter((name) => name.startsWith(JSON_VAR_PREFIX))
      .map((name) => name.slice(JSON_VAR_PREFIX.length)),
    secrets: vars[SECRET_NAMES_VAR] ? JSON.parse(vars[SECRET_NAMES_VAR]) : [],
  };
};
