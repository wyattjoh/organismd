// PROTOTYPE: the layouts the variants compare, all placing the same
// fixed-size cards and answering each card's top-left corner.
import { Graph as DagreGraph, layout as dagreLayout } from "@dagrejs/dagre";
import type { Graph, Role } from "./graph.ts";

/**
 * The layouts the prototype compares: hand-placed rows, plain dagre, and
 * dagre with no row holding more than the given number of cards.
 */
export type Algorithm = "rows" | "dagre" | `dagre-wrap-${number}`;

/**
 * Every card's size, which each layout places.
 */
export const CARD = { width: 280, height: 118 };

/**
 * A point on the canvas.
 */
export type Point = { x: number; y: number };

const GAP_X = 32;
const GAP_Y = 72;

// Rows: hand-placed. Triggers above the Worker, its bindings wrapped four to
// a row below, and whatever runs behind a binding in a last row under its
// parent.
const rows = (graph: Graph) => {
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
  return positions;
};

// Dagre: Sugiyama-style ranking with network-simplex placement, which
// breaks the consumed-queue cycle itself.
const dagreOnce = (graph: Graph) => {
  const g = new DagreGraph();
  g.setGraph({ rankdir: "TB", nodesep: GAP_X, ranksep: GAP_Y });
  g.setDefaultEdgeLabel(() => ({}));
  for (const node of graph.nodes) g.setNode(node.id, { ...CARD });
  for (const edge of graph.edges) g.setEdge(edge.source, edge.target);
  dagreLayout(g);
  return new Map(
    graph.nodes.map((n) => {
      const { x, y } = g.node(n.id);
      return [n.id, { x: x - CARD.width / 2, y: y - CARD.height / 2 }] as const;
    }),
  );
};

// Lays `ids` side by side, each as near its wanted x as it can get without
// overlapping the one before, then shifts the row back so it stays centred
// on what was wanted.
const spread = (ids: readonly string[], wanted: (id: string) => number) => {
  const sorted = [...ids].sort((a, b) => wanted(a) - wanted(b));
  const xs: number[] = [];
  for (const id of sorted) {
    const previous = xs.at(-1);
    xs.push(
      previous === undefined ? wanted(id) : Math.max(wanted(id), previous + CARD.width + GAP_X),
    );
  }
  const drift = sorted.reduce((sum, id, i) => sum + xs[i]! - wanted(id), 0) / sorted.length;
  return new Map(sorted.map((id, i) => [id, xs[i]! - drift]));
};

// Dagre, then any row of more than `perRow` cards is broken into centred
// rows of `perRow` in dagre's own order, pushing every row below it down.
// Rows after a break re-centre each card under the cards that lead to it.
const dagre = (graph: Graph, perRow = Infinity) => {
  const laid = dagreOnce(graph);
  const ranks = new Map<number, string[]>();
  for (const [id, { y }] of laid) {
    ranks.set(Math.round(y), [...(ranks.get(Math.round(y)) ?? []), id]);
  }
  const positions = new Map<string, Point>();
  let y = 0;
  let wrapped = false;
  for (const [, ids] of [...ranks].sort((a, b) => a[0] - b[0])) {
    const parents = (id: string) =>
      graph.edges
        .filter((e) => e.target === id && positions.has(e.source))
        .map((e) => positions.get(e.source)!.x);
    const wanted = (id: string) => {
      const xs = parents(id);
      return wrapped && xs.length > 0 ? xs.reduce((a, b) => a + b) / xs.length : laid.get(id)!.x;
    };
    if (ids.length <= perRow) {
      for (const [id, x] of spread(ids, wanted)) positions.set(id, { x, y });
      y += CARD.height + GAP_Y;
      continue;
    }
    wrapped = true;
    const ordered = [...ids].sort((a, b) => laid.get(a)!.x - laid.get(b)!.x);
    const centre = ordered.reduce((sum, id) => sum + laid.get(id)!.x, 0) / ordered.length;
    for (let i = 0; i < ordered.length; i += perRow) {
      const row = ordered.slice(i, i + perRow);
      const width = row.length * CARD.width + (row.length - 1) * GAP_X;
      row.forEach((id, j) =>
        positions.set(id, {
          x: centre - width / 2 + CARD.width / 2 + j * (CARD.width + GAP_X) - CARD.width / 2,
          y,
        }),
      );
      y += CARD.height + GAP_Y;
    }
  }
  return positions;
};

/**
 * Lays `graph` out with `algorithm`.
 */
export const layoutGraph = (graph: Graph, algorithm: Algorithm): Map<string, Point> => {
  if (algorithm === "rows") return rows(graph);
  if (algorithm === "dagre") return dagre(graph);
  return dagre(graph, Number(algorithm.slice("dagre-wrap-".length)));
};
