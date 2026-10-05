// PROTOTYPE: the App detail's Bindings tab. Three read-only layouts of the
// same graph, picked by the floating switcher: `flow` (workflow-editor's
// top-down cards), `hub` (the Worker at the centre, bindings around it) and
// `lanes` (columns from trigger to resource, a binding and its resource
// drawn apart).
import "@xyflow/react/dist/base.css";
import {
  Background,
  BackgroundVariant,
  EdgeLabelRenderer,
  getSmoothStepPath,
  getStraightPath,
  Handle,
  Panel,
  Position,
  ReactFlow,
  useNodesInitialized,
  useReactFlow,
  type Edge,
  type EdgeProps,
  type Node,
  type NodeProps,
} from "@xyflow/react";
import {
  Archive,
  Clock,
  Container,
  Cpu,
  Cuboid,
  Database,
  FileStack,
  Globe,
  Inbox,
  KeyRound,
  Maximize,
  Minus,
  Plus,
  Variable,
  X,
} from "lucide-react";
import { useEffect, useMemo, useState, type CSSProperties } from "react";
import type { AppConfig } from "../../config.ts";
import { useAppConfig } from "../../data.ts";
import type { AppStatus } from "../../status.ts";
import { Button, cn, Tag } from "../../ui/ui.tsx";
import { buildGraph, type Graph, type GraphNode, type Kind, type Role } from "./graph.ts";

/**
 * The three layouts the prototype compares.
 */
export type GraphLayout = "flow" | "hub" | "lanes";

// workflow-editor's accent/body pairs, one per kind.
const KINDS: Record<Kind, { label: string; accent: string; body: string; Icon: typeof Cpu }> = {
  worker: { label: "Worker", accent: "#9875ff", body: "#272438", Icon: Cpu },
  host: { label: "Host", accent: "#75aaff", body: "#242c38", Icon: Globe },
  cron: { label: "Cron", accent: "#ff7575", body: "#382424", Icon: Clock },
  d1: { label: "D1", accent: "#75caff", body: "#243038", Icon: Database },
  r2: { label: "R2", accent: "#ffb575", body: "#382d24", Icon: Archive },
  kv: { label: "KV", accent: "#75ff77", body: "#243824", Icon: KeyRound },
  queue: { label: "Queue", accent: "#ff75e3", body: "#382434", Icon: Inbox },
  do: { label: "Durable Object", accent: "#75ffd3", body: "#243832", Icon: Cuboid },
  container: { label: "Container", accent: "#ffe175", body: "#383424", Icon: Container },
  assets: { label: "Assets", accent: "#c9c9d6", body: "#2a2a31", Icon: FileStack },
  env: { label: "Env", accent: "#a99fc8", body: "#29272f", Icon: Variable },
};

const alpha = (hex: string, opacity: number) =>
  `${hex}${Math.round(opacity * 255)
    .toString(16)
    .padStart(2, "0")}`;

type NodeData = { node: GraphNode; active: boolean; dim: boolean };
type EdgeData = {
  from: string;
  to: string;
  label: string | undefined;
  dashed: boolean;
  active: boolean;
  dim: boolean;
  straight: boolean;
};

const handleStyle = (accent: string): CSSProperties => ({
  width: 8,
  height: 8,
  minWidth: 0,
  minHeight: 0,
  borderRadius: 9999,
  border: 0,
  background: accent,
  boxShadow: `0 0 0 2px ${alpha(accent, 0.3)}, inset 0 1px 0 rgb(255 255 255 / 0.3)`,
});

// Flow: workflow-editor's node card, header over a tinted body.
const CardNode = ({ data }: NodeProps<Node<NodeData>>) => {
  const { node, active, dim } = data;
  const kind = KINDS[node.kind];
  return (
    <div
      style={{
        borderColor: alpha(kind.accent, active ? 0.7 : 0.2),
        background: alpha(kind.accent, 0.1),
        boxShadow: active ? `0 0 0 4px ${alpha(kind.accent, 0.16)}` : undefined,
      }}
      className={cn(
        "flex w-[280px] cursor-pointer flex-col gap-[3px] rounded-[12px] border px-[5px] pt-[5px] pb-[7px] backdrop-blur-[16px] transition-[opacity,border-color,box-shadow] duration-200",
        dim && "opacity-35",
      )}
    >
      <Handle type="target" position={Position.Top} style={handleStyle(kind.accent)} />
      <div className="flex h-9 items-center gap-2 px-2">
        <kind.Icon className="size-[18px]" style={{ color: kind.accent }} />
        <span className="text-[14px] font-medium" style={{ color: kind.accent }}>
          {kind.label}
        </span>
        <span className="ml-auto text-[12px] text-white/30">{ROLE_LABEL[node.role]}</span>
      </div>
      <div
        className="flex flex-col gap-0.5 rounded-[10px] px-3 py-3"
        style={{ background: kind.body }}
      >
        <span className="truncate text-[14px] font-semibold text-white">{node.title}</span>
        <span className="truncate text-[13px] text-white/40">{node.subtitle}</span>
      </div>
      <Handle type="source" position={Position.Bottom} style={handleStyle(kind.accent)} />
    </div>
  );
};

const centred: CSSProperties = {
  top: "50%",
  left: "50%",
  transform: "translate(-50%,-50%)",
  opacity: 0,
  border: 0,
};

// Hub: a compact chip; the Worker gets a larger, glowing one.
const PillNode = ({ data }: NodeProps<Node<NodeData>>) => {
  const { node, active, dim } = data;
  const kind = KINDS[node.kind];
  const hub = node.role === "worker";
  return (
    <div
      style={{
        borderColor: alpha(kind.accent, active || hub ? 0.6 : 0.2),
        background: hub ? kind.body : alpha(kind.accent, 0.08),
        boxShadow: hub
          ? `0 0 48px ${alpha(kind.accent, 0.25)}`
          : active
            ? `0 0 0 4px ${alpha(kind.accent, 0.16)}`
            : undefined,
      }}
      className={cn(
        "relative flex cursor-pointer items-center gap-3 rounded-[14px] border backdrop-blur-[16px] transition-[opacity,border-color] duration-200",
        hub ? "h-[72px] w-[260px] px-3.5" : "h-[52px] w-[220px] px-2.5",
        dim && "opacity-35",
      )}
    >
      <Handle type="target" position={Position.Top} style={centred} />
      <span
        className={cn("grid shrink-0 place-items-center rounded-[9px]", hub ? "size-10" : "size-8")}
        style={{ background: hub ? alpha(kind.accent, 0.15) : kind.body }}
      >
        <kind.Icon className={hub ? "size-5" : "size-4"} style={{ color: kind.accent }} />
      </span>
      <span className="flex min-w-0 flex-col">
        <span
          className={cn("truncate font-semibold text-white", hub ? "text-[15px]" : "text-[13px]")}
        >
          {node.title}
        </span>
        <span className="truncate text-[11px] text-white/40">{node.subtitle}</span>
      </span>
      <Handle type="source" position={Position.Bottom} style={centred} />
    </div>
  );
};

// Lanes: a row card with an accent edge, read left to right.
const RowNode = ({ data }: NodeProps<Node<NodeData>>) => {
  const { node, active, dim } = data;
  const kind = KINDS[node.kind];
  return (
    <div
      style={{
        boxShadow: active
          ? `0 0 0 1px ${alpha(kind.accent, 0.6)}, 0 0 0 4px ${alpha(kind.accent, 0.14)}`
          : undefined,
      }}
      className={cn(
        "relative flex h-[56px] w-[230px] cursor-pointer items-center gap-3 overflow-hidden rounded-[10px] bg-card px-3 shadow-card transition-[opacity] duration-200",
        dim && "opacity-35",
      )}
    >
      <span
        aria-hidden
        className="absolute inset-y-0 left-0 w-0.5"
        style={{ background: kind.accent }}
      />
      <Handle type="target" position={Position.Left} style={handleStyle(kind.accent)} />
      <kind.Icon className="size-4 shrink-0" style={{ color: kind.accent }} />
      <span className="flex min-w-0 flex-col">
        <span className="truncate font-mono text-[13px] text-white">{node.title}</span>
        <span className="truncate text-[11px] text-white/40">{node.subtitle}</span>
      </span>
      <Handle type="source" position={Position.Right} style={handleStyle(kind.accent)} />
    </div>
  );
};

const LaneNode = ({ data }: NodeProps<Node<{ label: string }>>) => (
  <div className="w-[230px] text-[11px] font-semibold tracking-[0.08em] text-white/30 uppercase">
    {data.label}
  </div>
);

const GradientEdge = ({
  id,
  sourceX,
  sourceY,
  targetX,
  targetY,
  sourcePosition,
  targetPosition,
  data,
}: EdgeProps<Edge<EdgeData>>) => {
  const [path, labelX, labelY] = data!.straight
    ? getStraightPath({ sourceX, sourceY, targetX, targetY })
    : getSmoothStepPath({
        sourceX,
        sourceY,
        targetX,
        targetY,
        sourcePosition,
        targetPosition,
        borderRadius: 8,
      });
  const gradient = `g-${id.replace(/[^a-zA-Z0-9]/g, "-")}`;
  return (
    <>
      <defs>
        <linearGradient
          id={gradient}
          gradientUnits="userSpaceOnUse"
          x1={sourceX}
          y1={sourceY}
          x2={targetX}
          y2={targetY}
        >
          <stop offset="0" stopColor={data!.from} />
          <stop offset="1" stopColor={data!.to} />
        </linearGradient>
      </defs>
      <path
        d={path}
        fill="none"
        stroke={`url(#${gradient})`}
        strokeWidth={2}
        strokeLinecap="round"
        strokeDasharray={data!.dashed ? "4 8" : undefined}
        className={cn(
          "transition-opacity duration-200",
          data!.dashed && data!.active && "animate-dash-flow",
        )}
        opacity={data!.active ? 1 : data!.dim ? 0.12 : 0.4}
      />
      {data!.label && (
        <EdgeLabelRenderer>
          <span
            style={{ transform: `translate(-50%,-50%) translate(${labelX}px,${labelY}px)` }}
            className={cn(
              "pointer-events-none absolute rounded-[6px] bg-raise px-1.5 text-[11px] leading-5 text-white/50 shadow-tag transition-opacity",
              data!.dim && "opacity-30",
            )}
          >
            {data!.label}
          </span>
        </EdgeLabelRenderer>
      )}
    </>
  );
};

const nodeTypes = { card: CardNode, pill: PillNode, row: RowNode, lane: LaneNode };
const edgeTypes = { gradient: GradientEdge };

const ROLE_LABEL: Record<Role, string> = {
  trigger: "Invokes",
  worker: "Worker",
  binding: "Binding",
  resource: "Resource",
  runtime: "Runtime",
};

type Positions = Map<string, { x: number; y: number }>;

// Flow: workflow-editor's top-down column. Triggers above the Worker, its
// bindings wrapped four to a row below, and whatever runs behind a binding
// in a last row under its parent.
const flowLayout = (graph: Graph): Positions => {
  const [w, h, gx, gy, perRow] = [280, 110, 32, 72, 4];
  const positions: Positions = new Map();
  let y = 0;
  const row = (ids: readonly string[]) => {
    const width = ids.length * w + (ids.length - 1) * gx;
    ids.forEach((id, i) => positions.set(id, { x: -width / 2 + i * (w + gx), y }));
    y += h + gy;
  };
  const byRole = (role: Role) => graph.nodes.filter((n) => n.role === role).map((n) => n.id);
  const triggers = byRole("trigger");
  if (triggers.length > 0) row(triggers);
  row(["worker"]);
  const bindings = [...byRole("binding"), ...byRole("resource")];
  for (let i = 0; i < bindings.length; i += perRow) row(bindings.slice(i, i + perRow));
  const taken: number[] = [];
  for (const id of byRole("runtime")) {
    const parent = graph.edges.find((e) => e.target === id && positions.has(e.source));
    let x = positions.get(parent?.source ?? "worker")!.x;
    while (taken.some((t) => Math.abs(t - x) < w + gx)) x += w + gx;
    taken.push(x);
    positions.set(id, { x, y });
  }
  return positions;
};

// Hub: the Worker at the origin, its neighbours on a ring with triggers
// across the top, and anything further out beyond its parent.
const hubLayout = (graph: Graph): Positions => {
  const positions: Positions = new Map([["worker", { x: -130, y: -36 }]]);
  const adjacent = new Set(
    graph.edges.flatMap((e) =>
      e.source === "worker" ? [e.target] : e.target === "worker" ? [e.source] : [],
    ),
  );
  const ring = graph.nodes
    .filter((n) => adjacent.has(n.id))
    .sort((a, b) => Number(b.role === "trigger") - Number(a.role === "trigger"));
  const triggers = ring.filter((n) => n.role === "trigger").length;
  const radius = Math.max(300, ring.length * 46);
  const step = (Math.PI * 2) / Math.max(ring.length, 1);
  const start = -Math.PI / 2 - ((triggers - 1) * step) / 2;
  const angles = new Map<string, number>();
  ring.forEach((node, index) => {
    const angle = start + index * step;
    angles.set(node.id, angle);
    positions.set(node.id, {
      x: Math.cos(angle) * radius - 110,
      y: Math.sin(angle) * radius * 0.72 - 26,
    });
  });
  for (const node of graph.nodes) {
    if (positions.has(node.id)) continue;
    const parent = graph.edges.find((e) => e.target === node.id && angles.has(e.source));
    const angle = angles.get(parent?.source ?? "") ?? Math.PI / 2;
    const outer = radius + 260;
    positions.set(node.id, {
      x: Math.cos(angle) * outer - 110,
      y: Math.sin(angle) * outer * 0.72 - 26,
    });
  }
  return positions;
};

const LANES: readonly { role: Role; label: string }[] = [
  { role: "trigger", label: "Invokes" },
  { role: "worker", label: "Worker" },
  { role: "binding", label: "Bindings (env)" },
  { role: "resource", label: "Resources" },
  { role: "runtime", label: "Behind" },
];

// Lanes: one column per role, skipping empty ones. The first columns are
// centred; a resource, or whatever runs behind it, lines up with its parent
// row when that row is free in its own column.
const lanesLayout = (graph: Graph) => {
  const pitch = 76;
  const positions: Positions = new Map();
  const headers: { id: string; label: string; x: number; y: number }[] = [];
  const columns = LANES.map((lane) => ({
    ...lane,
    nodes: graph.nodes.filter((n) => n.role === lane.role),
  })).filter((lane) => lane.nodes.length > 0);
  const tallest = Math.max(...columns.map((c) => c.nodes.length));
  columns.forEach((column, index) => {
    const x = index * 310;
    headers.push({ id: `lane:${column.role}`, label: column.label, x, y: -44 });
    if (column.role !== "resource" && column.role !== "runtime") {
      const top = ((tallest - column.nodes.length) * pitch) / 2;
      column.nodes.forEach((node, row) => positions.set(node.id, { x, y: top + row * pitch }));
      return;
    }
    const used = new Set<number>();
    for (const node of column.nodes) {
      const parent = graph.edges.find((e) => e.target === node.id && positions.has(e.source));
      let row = Math.round((positions.get(parent?.source ?? "")?.y ?? 0) / pitch);
      while (used.has(row)) row += 1;
      used.add(row);
      positions.set(node.id, { x, y: row * pitch });
    }
  });
  return { positions, headers };
};

const Controls = () => {
  const flow = useReactFlow();
  const measured = useNodesInitialized();
  useEffect(() => {
    if (measured) void flow.fitView({ padding: 0.15 });
  }, [measured, flow]);
  return (
    <Panel position="bottom-left" className="flex flex-col gap-1.5">
      {[
        { label: "Zoom in", Icon: Plus, run: () => flow.zoomIn({ duration: 200 }) },
        { label: "Zoom out", Icon: Minus, run: () => flow.zoomOut({ duration: 200 }) },
        {
          label: "Fit view",
          Icon: Maximize,
          run: () => flow.fitView({ duration: 300, padding: 0.2 }),
        },
      ].map(({ label, Icon, run }) => (
        <Button key={label} variant="raised" size="icon" aria-label={label} onClick={run}>
          <Icon className="size-4 text-white/70" />
        </Button>
      ))}
    </Panel>
  );
};

const Inspector = ({
  node,
  graph,
  config,
  onSelect,
}: {
  node: GraphNode;
  graph: Graph;
  config: AppConfig;
  onSelect: (id: string | undefined) => void;
}) => {
  const kind = KINDS[node.kind];
  const titles = new Map(graph.nodes.map((n) => [n.id, n]));
  const links = graph.edges.flatMap((edge) =>
    edge.source === node.id
      ? [{ dir: "→", other: titles.get(edge.target)!, label: edge.label }]
      : edge.target === node.id
        ? [{ dir: "←", other: titles.get(edge.source)!, label: edge.label }]
        : [],
  );
  return (
    <aside className="absolute top-3 right-3 z-10 flex max-h-[calc(100%-24px)] w-[340px] animate-fade-in flex-col gap-1 overflow-hidden rounded-[16px] bg-raise p-1 shadow-raised">
      <header className="flex h-11 shrink-0 items-center gap-2 px-3">
        <kind.Icon className="size-[18px]" style={{ color: kind.accent }} />
        <span className="text-[14px] font-medium" style={{ color: kind.accent }}>
          {kind.label}
        </span>
        <Tag tone="neutral" className="ml-1">
          {ROLE_LABEL[node.role]}
        </Tag>
        <Button
          variant="ghost"
          size="icon"
          aria-label="Close"
          className="ml-auto"
          onClick={() => onSelect(undefined)}
        >
          <X className="size-4 text-white/50" />
        </Button>
      </header>
      <div className="flex min-h-0 flex-col overflow-y-auto rounded-[12px] bg-card shadow-card">
        <div className="flex flex-col gap-0.5 px-4 py-3.5" style={{ background: kind.body }}>
          <span className="font-mono text-[14px] font-semibold break-all text-white">
            {node.title}
          </span>
          <span className="text-[13px] text-white/40">{node.subtitle}</span>
        </div>
        <dl className="divide-y divide-black/40">
          {node.details.map(([label, value]) => (
            <div key={label} className="flex items-baseline justify-between gap-4 px-4 py-2.5">
              <dt className="shrink-0 text-[13px] text-white/50">{label}</dt>
              <dd className="truncate text-right font-mono text-[12px] text-white/90">{value}</dd>
            </div>
          ))}
        </dl>
        {links.length > 0 && (
          <div className="flex flex-col gap-1.5 border-t border-black/40 px-4 py-3">
            <span className="text-[12px] text-white/40">Connected</span>
            <div className="flex flex-wrap gap-1.5">
              {links.map(({ dir, other, label }) => (
                <Button
                  key={`${dir}${other.id}`}
                  variant="field"
                  size="xs"
                  onClick={() => onSelect(other.id)}
                  className="gap-1"
                >
                  <span className="text-white/40">{dir}</span>
                  <span style={{ color: KINDS[other.kind].accent }}>{other.title}</span>
                  {label && <span className="text-white/30">{label}</span>}
                </Button>
              ))}
            </div>
          </div>
        )}
      </div>
      <p className="px-3 py-2 text-[11px] text-white/30">
        From Artifact <span className="font-mono">{config.artifact}</span>, committed as{" "}
        <span className="font-mono">{config.version}</span>
      </p>
    </aside>
  );
};

const Canvas = ({
  app,
  config,
  layout,
}: {
  app: AppStatus;
  config: AppConfig;
  layout: GraphLayout;
}) => {
  const [selected, setSelected] = useState<string | undefined>();
  const graph = useMemo(() => buildGraph(app, config, layout === "lanes"), [app, config, layout]);

  const { nodes, edges } = useMemo(() => {
    const neighbours = new Set(
      selected === undefined
        ? []
        : graph.edges.flatMap((e) =>
            e.source === selected || e.target === selected ? [e.source, e.target] : [],
          ),
    );
    const placed =
      layout === "flow"
        ? { positions: flowLayout(graph), headers: [] }
        : layout === "hub"
          ? { positions: hubLayout(graph), headers: [] }
          : lanesLayout(graph);
    const type = layout === "flow" ? "card" : layout === "hub" ? "pill" : "row";
    const kinds = new Map(graph.nodes.map((n) => [n.id, n.kind]));
    return {
      nodes: [
        ...graph.nodes.map((node): Node => ({
          id: node.id,
          type,
          position: placed.positions.get(node.id)!,
          data: {
            node,
            active: node.id === selected,
            dim: selected !== undefined && !neighbours.has(node.id),
          } satisfies NodeData,
        })),
        ...placed.headers.map((header): Node => ({
          id: header.id,
          type: "lane",
          position: { x: header.x, y: header.y },
          data: { label: header.label },
          selectable: false,
        })),
      ],
      edges: graph.edges.map((edge): Edge => ({
        id: edge.id,
        source: edge.source,
        target: edge.target,
        type: "gradient",
        data: {
          from: KINDS[kinds.get(edge.source)!].accent,
          to: KINDS[kinds.get(edge.target)!].accent,
          label: edge.label,
          dashed: edge.dashed ?? false,
          active: edge.source === selected || edge.target === selected,
          dim: selected !== undefined && edge.source !== selected && edge.target !== selected,
          straight: layout === "hub",
        } satisfies EdgeData,
      })),
    };
  }, [graph, layout, selected]);

  const node = graph.nodes.find((n) => n.id === selected);
  return (
    <ReactFlow
      key={`${app.name}:${layout}`}
      nodes={nodes}
      edges={edges}
      nodeTypes={nodeTypes}
      edgeTypes={edgeTypes}
      colorMode="dark"
      nodesDraggable={false}
      nodesConnectable={false}
      elementsSelectable={false}
      edgesFocusable={false}
      onNodeClick={(_, clicked) => !clicked.id.startsWith("lane:") && setSelected(clicked.id)}
      onPaneClick={() => setSelected(undefined)}
      fitView
      fitViewOptions={{ padding: 0.2 }}
      minZoom={0.25}
      maxZoom={1.5}
      style={{ background: "#0e0e12" }}
    >
      <Background variant={BackgroundVariant.Dots} gap={10.86} size={1.15} color="#1b1b20" />
      <Controls />
      {node && <Inspector node={node} graph={graph} config={config} onSelect={setSelected} />}
    </ReactFlow>
  );
};

/**
 * The Bindings tab: the App's committed config as a read-only graph.
 */
export const BindingsCanvas = ({ app, layout }: { app: AppStatus; layout: GraphLayout }) => {
  const config = useAppConfig(app.name, app.version);
  return (
    <div className="relative h-[calc(100dvh-176px)] min-h-[480px] overflow-hidden rounded-[12px] shadow-card">
      {config.isPending && (
        <p className="grid h-full place-items-center text-[14px] text-white/40">Loading config…</p>
      )}
      {config.isError && (
        <p className="grid h-full place-items-center text-[14px] text-err">
          Couldn't read config: {String(config.error)}
        </p>
      )}
      {config.data === null && (
        <p className="grid h-full place-items-center text-[14px] text-white/40">
          No Version committed, so there is no config to show.
        </p>
      )}
      {config.data && <Canvas app={app} config={config.data} layout={layout} />}
    </div>
  );
};
