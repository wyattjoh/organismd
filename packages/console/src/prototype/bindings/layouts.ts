// PROTOTYPE: the layout algorithms the variants compare, all placing the
// same fixed-size cards. Each answers node positions (top-left corners) and,
// when the algorithm routes edges itself, each edge's points.
import { Graph as DagreGraph, layout as dagreLayout } from "@dagrejs/dagre";
import ELK, { type ElkExtendedEdge, type ElkNode } from "elkjs/lib/elk.bundled.js";
import type { Graph, Role } from "./graph.ts";

/**
 * The algorithms the prototype compares.
 */
export type Algorithm = "rows" | "dagre" | ElkAlgorithm;

type ElkAlgorithm = "elk-layered" | "elk-radial" | "elk-stress";

/**
 * How a variant draws edges the algorithm didn't route.
 */
export type EdgeStyle = "step" | "straight";

/**
 * Every card's size, which each algorithm lays out.
 */
export const CARD = { width: 280, height: 118 };

/**
 * A point on the canvas.
 */
export type Point = { x: number; y: number };

/**
 * Where an algorithm put everything.
 */
export type Placement = {
  positions: Map<string, Point>;
  /** Edge routes by edge id, when the algorithm routed them. */
  routes: Map<string, Point[]>;
  edgeStyle: EdgeStyle;
};

const GAP_X = 32;
const GAP_Y = 72;

// Rows: hand-placed. Triggers above the Worker, its bindings wrapped four to
// a row below, and whatever runs behind a binding in a last row under its
// parent.
const rows = (graph: Graph): Placement => {
  const perRow = 4;
  const positions = new Map<string, Point>();
  let y = 0;
  const row = (ids: readonly string[]) => {
    const width = ids.length * CARD.width + (ids.length - 1) * GAP_X;
    ids.forEach((id, i) => positions.set(id, { x: -width / 2 + i * (CARD.width + GAP_X), y }));
    y += CARD.height + GAP_Y;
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
    while (taken.some((t) => Math.abs(t - x) < CARD.width + GAP_X)) x += CARD.width + GAP_X;
    taken.push(x);
    positions.set(id, { x, y });
  }
  return { positions, routes: new Map(), edgeStyle: "step" };
};

// Dagre: Sugiyama-style ranking with network-simplex placement. It breaks
// the consumed-queue cycle itself.
const dagre = (graph: Graph): Placement => {
  const g = new DagreGraph();
  g.setGraph({ rankdir: "TB", nodesep: GAP_X, ranksep: GAP_Y });
  g.setDefaultEdgeLabel(() => ({}));
  for (const node of graph.nodes) g.setNode(node.id, { ...CARD });
  for (const edge of graph.edges) g.setEdge(edge.source, edge.target);
  dagreLayout(g);
  const positions = new Map(
    graph.nodes.map((n) => {
      const { x, y } = g.node(n.id);
      return [n.id, { x: x - CARD.width / 2, y: y - CARD.height / 2 }] as const;
    }),
  );
  return { positions, routes: new Map(), edgeStyle: "step" };
};

const elk = new ELK();

const ELK_OPTIONS: Record<ElkAlgorithm, Record<string, string>> = {
  "elk-layered": {
    "elk.algorithm": "layered",
    "elk.direction": "DOWN",
    "elk.edgeRouting": "ORTHOGONAL",
    "elk.spacing.nodeNode": String(GAP_X),
    "elk.layered.spacing.nodeNodeBetweenLayers": String(GAP_Y),
    "elk.layered.spacing.edgeNodeBetweenLayers": "24",
    "elk.spacing.edgeEdge": "16",
    "elk.layered.nodePlacement.strategy": "NETWORK_SIMPLEX",
  },
  "elk-radial": {
    "elk.algorithm": "radial",
    "elk.spacing.nodeNode": String(GAP_X),
  },
  "elk-stress": {
    "elk.algorithm": "stress",
    "elk.stress.desiredEdgeLength": "300",
  },
};

// Radial needs a tree rooted at the Worker: every edge points away from it
// (a Host's and a consumed Queue's are turned around), the Worker comes
// first and is the only node nothing points at, and an edge that turning
// around duplicates is dropped.
const outward = (graph: Graph) => {
  const seen = new Set<string>();
  return graph.edges.flatMap((edge) => {
    const [source, target] =
      edge.target === "worker" ? [edge.target, edge.source] : [edge.source, edge.target];
    const key = `${source}->${target}`;
    if (seen.has(key)) return [];
    seen.add(key);
    return [{ ...edge, source, target }];
  });
};

const ports = (id: string): Pick<ElkNode, "layoutOptions" | "ports"> => ({
  layoutOptions: { "elk.portConstraints": "FIXED_POS" },
  ports: [
    {
      id: `${id}:in`,
      x: CARD.width / 2,
      y: 0,
      width: 0,
      height: 0,
      layoutOptions: { "elk.port.side": "NORTH" },
    },
    {
      id: `${id}:out`,
      x: CARD.width / 2,
      y: CARD.height,
      width: 0,
      height: 0,
      layoutOptions: { "elk.port.side": "SOUTH" },
    },
  ],
});

// ELK. For layered, every card has one port top-centre and one
// bottom-centre, where its handles are, so the routes it draws end exactly on
// them. Radial and stress don't route edges and ignore ports (radial can't
// even find its tree through them), so their edges join the cards directly.
const elkLayout = async (graph: Graph, algorithm: ElkAlgorithm): Promise<Placement> => {
  const radial = algorithm === "elk-radial";
  const ported = algorithm === "elk-layered";
  const nodes = radial
    ? [...graph.nodes].sort((a, b) => Number(b.id === "worker") - Number(a.id === "worker"))
    : graph.nodes;
  let laid = await elk.layout({
    id: "root",
    layoutOptions: ELK_OPTIONS[algorithm],
    children: nodes.map((node): ElkNode => ({
      id: node.id,
      ...CARD,
      ...(ported && ports(node.id)),
    })),
    edges: (radial ? outward(graph) : graph.edges).map((edge): ElkExtendedEdge => ({
      id: edge.id,
      sources: [ported ? `${edge.source}:out` : edge.source],
      targets: [ported ? `${edge.target}:in` : edge.target],
    })),
  });
  // Stress ignores the cards' size, so a second pass pushes overlapping
  // cards apart while keeping the shape it found.
  if (algorithm === "elk-stress") {
    laid = await elk.layout({
      ...laid,
      layoutOptions: {
        "elk.algorithm": "sporeOverlap",
        "elk.spacing.nodeNode": String(GAP_X),
      },
    });
  }
  const positions = new Map(
    (laid.children ?? []).map((n) => [n.id, { x: n.x ?? 0, y: n.y ?? 0 }] as const),
  );
  const routes = new Map<string, Point[]>();
  if (algorithm === "elk-layered") {
    for (const edge of laid.edges ?? []) {
      const section = edge.sections?.[0];
      if (!section) continue;
      routes.set(edge.id, [section.startPoint, ...(section.bendPoints ?? []), section.endPoint]);
    }
  }
  return {
    positions,
    routes,
    edgeStyle: algorithm === "elk-layered" ? "step" : "straight",
  };
};

/**
 * Lays `graph` out with `algorithm`.
 */
export const layoutGraph = async (graph: Graph, algorithm: Algorithm): Promise<Placement> => {
  switch (algorithm) {
    case "rows":
      return rows(graph);
    case "dagre":
      return dagre(graph);
    default:
      return elkLayout(graph, algorithm);
  }
};
