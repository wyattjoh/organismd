// PROTOTYPE: turns an App's committed config into a node graph. One Worker
// per App, so every edge starts or ends at it or hangs off one of its
// bindings; nothing links two Apps, since each has its own Prefix.
import type { AppConfig } from "../../config.ts";
import type { AppStatus } from "../../status.ts";

/**
 * What a graph node stands for.
 */
export type Kind =
  | "host"
  | "cron"
  | "worker"
  | "assets"
  | "env"
  | "kv"
  | "d1"
  | "r2"
  | "queue"
  | "do"
  | "container";

/**
 * Where a node sits in the request's path: what invokes the Worker, the
 * Worker, the names it binds, what those names resolve to, and what runs
 * behind a resource.
 */
export type Role = "trigger" | "worker" | "binding" | "resource" | "runtime";

/**
 * One node, independent of how a layout draws it.
 */
export type GraphNode = {
  id: string;
  kind: Kind;
  role: Role;
  title: string;
  /** What the card adds beyond the kind its header names; may be empty. */
  subtitle: string;
  details: readonly (readonly [string, string])[];
};

/**
 * One directed edge.
 */
export type GraphEdge = {
  id: string;
  source: string;
  target: string;
  label?: string | undefined;
  dashed?: boolean | undefined;
};

/**
 * A whole App's graph.
 */
export type Graph = { nodes: GraphNode[]; edges: GraphEdge[] };

/**
 * Builds an App's graph. `split` draws a binding and the resource it names
 * as two nodes; otherwise they share one.
 */
export const buildGraph = (app: AppStatus, config: AppConfig, split: boolean): Graph => {
  const nodes = new Map<string, GraphNode>();
  const edges: GraphEdge[] = [];
  const add = (node: GraphNode) => {
    if (!nodes.has(node.id)) nodes.set(node.id, node);
    return node.id;
  };
  const link = (source: string, target: string, label?: string, dashed?: boolean) =>
    edges.push({ id: `${source}->${target}`, source, target, label, dashed });

  const worker = add({
    id: "worker",
    kind: "worker",
    role: "worker",
    title: app.name,
    subtitle: `Primary · ${config.version}`,
    details: [
      ["Version", config.version],
      ["Artifact", config.artifact],
      ["Nodes", String(app.nodes.length)],
      ["Migrations", config.migrations.join(", ") || "none"],
    ],
  });

  for (const host of app.hosts) {
    link(
      add({
        id: `host:${host}`,
        kind: "host",
        role: "trigger",
        title: host,
        subtitle: "",
        details: [["Routes", "fetch"]],
      }),
      worker,
      "fetch",
    );
  }
  config.crons.forEach((cron, index) =>
    link(
      add({
        id: `cron:${index}`,
        kind: "cron",
        role: "trigger",
        title: cron,
        subtitle: "",
        details: [["Schedule", cron]],
      }),
      worker,
      "scheduled",
    ),
  );

  // A binding and the resource it names, merged or split.
  const bind = (
    kind: Kind,
    binding: string,
    resourceId: string,
    resource: string,
    resourceLabel: string,
    details: readonly (readonly [string, string])[],
  ) => {
    if (!split) {
      link(
        worker,
        add({
          id: resourceId,
          kind,
          role: "binding",
          title: binding,
          subtitle: kind === "do" ? `class ${resource}` : resource,
          details: [["Binding", binding], [resourceLabel, resource], ...details],
        }),
      );
      return resourceId;
    }
    const bindingId = add({
      id: `binding:${binding}`,
      kind,
      role: "binding",
      title: binding,
      subtitle: `env.${binding}`,
      details: [
        ["Binding", binding],
        [resourceLabel, resource],
      ],
    });
    link(worker, bindingId);
    const target = add({
      id: resourceId,
      kind,
      role: "resource",
      title: resource,
      subtitle: "",
      details: [[resourceLabel, resource], ...details],
    });
    link(bindingId, target);
    return target;
  };

  for (const { binding, resource } of config.d1) {
    bind("d1", binding, `d1:${resource}`, resource, "D1 database", []);
  }
  for (const { binding, resource } of config.r2) {
    bind("r2", binding, `r2:${resource}`, resource, "R2 bucket", []);
  }
  for (const { binding, resource } of config.kv) {
    bind("kv", binding, `kv:${resource}`, resource, "KV namespace", []);
  }
  for (const { binding, resource } of config.producers) {
    bind("queue", binding, `queue:${resource}`, resource, "Queue", [["Produces", "yes"]]);
  }
  for (const { name, class_name } of config.durableObjects) {
    const container = config.containers.find((c) => c.class_name === class_name);
    const target = bind("do", name, `do:${class_name}`, class_name, "Durable Object class", [
      ["Storage", "SQLite"],
      ["Migration", `class:${class_name}`],
      ["Container", container ? "yes" : "no"],
    ]);
    if (!container) continue;
    link(
      target,
      add({
        id: `container:${class_name}`,
        kind: "container",
        role: "runtime",
        title: container.image.split("/").at(-1) ?? container.image,
        subtitle: container.instance_type,
        details: [
          ["Class", class_name],
          ["Image", container.image],
          ["Instance type", container.instance_type],
          ["Max instances", String(container.max_instances)],
        ],
      }),
      "runs",
    );
  }

  for (const consumer of config.consumers) {
    const id = `queue:${consumer.queue}`;
    const settings: [string, string][] = [
      ["Batch size", String(consumer.max_batch_size ?? "default")],
      ["Max retries", String(consumer.max_retries ?? "default")],
    ];
    const existing = nodes.get(id);
    if (existing) {
      nodes.set(id, {
        ...existing,
        details: [...existing.details, ["Consumed", "yes"], ...settings],
      });
    } else {
      add({
        id,
        kind: "queue",
        role: "trigger",
        title: consumer.queue,
        subtitle: "consumed",
        details: [["Queue", consumer.queue], ["Consumed", "yes"], ...settings],
      });
    }
    link(id, worker, "queue", true);
    if (!consumer.dead_letter_queue) continue;
    link(
      id,
      add({
        id: `queue:${consumer.dead_letter_queue}`,
        kind: "queue",
        role: "runtime",
        title: consumer.dead_letter_queue,
        subtitle: `dead letters of ${consumer.queue}`,
        details: [
          ["Queue", consumer.dead_letter_queue],
          ["Receives", `${consumer.queue} failures`],
        ],
      }),
      "dead letters",
      true,
    );
  }

  if (config.assets) {
    link(
      worker,
      add({
        id: "assets",
        kind: "assets",
        role: "binding",
        title: config.assets.binding,
        subtitle: `${config.assets.files} files`,
        details: [
          ["Binding", config.assets.binding],
          ["Files", String(config.assets.files)],
        ],
      }),
    );
  }
  const envCount = config.vars.length + config.json.length + config.secrets.length;
  if (envCount > 0) {
    link(
      worker,
      add({
        id: "env",
        kind: "env",
        role: "binding",
        title: "Environment",
        subtitle: [
          config.vars.length && `${config.vars.length} vars`,
          config.json.length && `${config.json.length} JSON`,
          config.secrets.length && `${config.secrets.length} brokered secrets`,
        ]
          .filter(Boolean)
          .join(" · "),
        details: [
          ...config.vars.map((name) => [name, "var"] as const),
          ...config.json.map((name) => [name, "JSON"] as const),
          ...config.secrets.map((name) => [name, "Brokered secret"] as const),
        ],
      }),
    );
  }

  return { nodes: [...nodes.values()], edges };
};
