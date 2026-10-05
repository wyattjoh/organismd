// PROTOTYPE: the App detail's Bindings tab: workflow-editor's cards on a
// read-only canvas, laid out by whichever algorithm the floating switcher
// picks (`layouts.ts`).
import "@xyflow/react/dist/base.css";
import { useQuery } from "@tanstack/react-query";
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
import { Button, Tag } from "../../ui/ui.tsx";
import { buildGraph, type Graph, type GraphNode, type Kind, type Role } from "./graph.ts";
import { CARD, layoutGraph, type Algorithm, type EdgeStyle, type Point } from "./layouts.ts";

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

const ROLE_LABEL: Record<Role, string> = {
  trigger: "Invokes",
  worker: "Worker",
  binding: "Binding",
  resource: "Resource",
  runtime: "Runtime",
};

const alpha = (hex: string, opacity: number) =>
  `${hex}${Math.round(opacity * 255)
    .toString(16)
    .padStart(2, "0")}`;

/** `centred` hides the handles at the card's centre, for straight edges. */
type NodeData = { node: GraphNode; active: boolean; centred: boolean };
type EdgeData = {
  from: string;
  to: string;
  label: string | undefined;
  dashed: boolean;
  style: EdgeStyle;
  route: Point[] | undefined;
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

// Straight edges meet at the card's centre, under the card, so they read as
// joining the cards rather than their top and bottom.
const centredHandle: CSSProperties = {
  top: "50%",
  left: "50%",
  transform: "translate(-50%,-50%)",
  opacity: 0,
  border: 0,
};

// workflow-editor's node card, header over a tinted body, at the fixed size
// every layout places.
const CardNode = ({ data }: NodeProps<Node<NodeData>>) => {
  const { node, active, centred } = data;
  const kind = KINDS[node.kind];
  const handle = centred ? centredHandle : handleStyle(kind.accent);
  return (
    <div
      style={{
        width: CARD.width,
        height: CARD.height,
        borderColor: alpha(kind.accent, active ? 0.45 : 0.2),
        background: alpha(kind.accent, 0.1),
      }}
      className="flex cursor-pointer flex-col gap-[3px] rounded-[12px] border px-[5px] pt-[5px] pb-[7px] backdrop-blur-[16px] transition-[border-color] duration-150 ease-power3-in-out"
    >
      <Handle type="target" position={Position.Top} style={handle} />
      <div className="flex h-9 shrink-0 items-center gap-2 px-2">
        <kind.Icon className="size-[18px]" style={{ color: kind.accent }} />
        <span className="text-[14px] font-medium" style={{ color: kind.accent }}>
          {kind.label}
        </span>
        {node.role !== "worker" && (
          <span className="ml-auto text-[12px] text-white/30">{ROLE_LABEL[node.role]}</span>
        )}
      </div>
      <div
        className="flex flex-1 flex-col justify-center gap-0.5 rounded-[10px] px-3 font-mono"
        style={{ background: kind.body }}
      >
        <span className="truncate text-[14px] font-semibold text-white">{node.title}</span>
        {node.subtitle && (
          <span className="truncate text-[13px] text-white/40">{node.subtitle}</span>
        )}
      </div>
      <Handle type="source" position={Position.Bottom} style={handle} />
    </div>
  );
};

// A polyline with its corners rounded, as workflow-editor's `roundedPath`
// draws its elbows; the label sits on its longest segment.
const roundedPath = (points: readonly Point[], radius = 8): [string, number, number] => {
  let d = `M ${points[0]!.x} ${points[0]!.y}`;
  for (let i = 1; i < points.length - 1; i++) {
    const [prev, at, next] = [points[i - 1]!, points[i]!, points[i + 1]!];
    const into = Math.hypot(at.x - prev.x, at.y - prev.y);
    const out = Math.hypot(next.x - at.x, next.y - at.y);
    const r = Math.min(radius, into / 2, out / 2);
    const a = { x: at.x - ((at.x - prev.x) / into) * r, y: at.y - ((at.y - prev.y) / into) * r };
    const b = { x: at.x + ((next.x - at.x) / out) * r, y: at.y + ((next.y - at.y) / out) * r };
    d += ` L ${a.x} ${a.y} Q ${at.x} ${at.y} ${b.x} ${b.y}`;
  }
  const last = points.at(-1)!;
  d += ` L ${last.x} ${last.y}`;
  const lengths = points.slice(1).map((p, i) => Math.hypot(p.x - points[i]!.x, p.y - points[i]!.y));
  const s = lengths.indexOf(Math.max(...lengths));
  return [d, (points[s]!.x + points[s + 1]!.x) / 2, (points[s]!.y + points[s + 1]!.y) / 2];
};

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
  const [path, labelX, labelY] = data!.route
    ? roundedPath(data!.route)
    : data!.style === "straight"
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
        opacity={0.4}
      />
      {data!.label && (
        <EdgeLabelRenderer>
          <span
            style={{ transform: `translate(-50%,-50%) translate(${labelX}px,${labelY}px)` }}
            className="pointer-events-none absolute rounded-[6px] bg-raise px-1.5 text-[11px] leading-5 text-white/50 shadow-tag"
          >
            {data!.label}
          </span>
        </EdgeLabelRenderer>
      )}
    </>
  );
};

const nodeTypes = { card: CardNode };
const edgeTypes = { gradient: GradientEdge };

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
        {node.role !== "worker" && (
          <Tag tone="neutral" className="ml-1">
            {ROLE_LABEL[node.role]}
          </Tag>
        )}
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
          {node.subtitle && <span className="text-[13px] text-white/40">{node.subtitle}</span>}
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
  algorithm,
}: {
  app: AppStatus;
  config: AppConfig;
  algorithm: Algorithm;
}) => {
  const [selected, setSelected] = useState<string | undefined>();
  const graph = useMemo(() => buildGraph(app, config, false), [app, config]);
  // ELK lays out asynchronously; every algorithm goes through the query so
  // the variants are handled alike.
  const placement = useQuery({
    queryKey: ["layout", algorithm, app.name, config.version, app.hosts],
    queryFn: () => layoutGraph(graph, algorithm),
    staleTime: Infinity,
  });

  const { nodes, edges } = useMemo(() => {
    if (!placement.data) return { nodes: [], edges: [] };
    const { positions, routes, edgeStyle } = placement.data;
    const kinds = new Map(graph.nodes.map((n) => [n.id, n.kind]));
    return {
      nodes: graph.nodes.map((node): Node => ({
        id: node.id,
        type: "card",
        position: positions.get(node.id) ?? { x: 0, y: 0 },
        data: {
          node,
          active: node.id === selected,
          centred: edgeStyle === "straight",
        } satisfies NodeData,
      })),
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
          style: edgeStyle,
          route: routes.get(edge.id),
        } satisfies EdgeData,
      })),
    };
  }, [graph, placement.data, selected]);

  if (placement.isError) {
    return (
      <p className="grid h-full place-items-center text-[14px] text-err">
        Layout failed: {String(placement.error)}
      </p>
    );
  }
  if (!placement.data) return null;
  const node = graph.nodes.find((n) => n.id === selected);
  return (
    <ReactFlow
      key={`${app.name}:${algorithm}`}
      nodes={nodes}
      edges={edges}
      nodeTypes={nodeTypes}
      edgeTypes={edgeTypes}
      colorMode="dark"
      nodesDraggable={false}
      nodesConnectable={false}
      elementsSelectable={false}
      edgesFocusable={false}
      onNodeClick={(_, clicked) => setSelected(clicked.id)}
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
export const BindingsCanvas = ({ app, algorithm }: { app: AppStatus; algorithm: Algorithm }) => {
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
      {config.data && <Canvas app={app} config={config.data} algorithm={algorithm} />}
    </div>
  );
};
