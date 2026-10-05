// PROTOTYPE: where the bindings graph's fixed-size cards go, as each card's
// top-left corner.
import type { Graph, Role } from "./graph.ts";

/**
 * Every card's size, which the layout places.
 */
export const CARD = { width: 280, height: 118 };

/**
 * A point on the canvas.
 */
export type Point = { x: number; y: number };

const GAP_X = 32;
const GAP_Y = 72;
const PER_ROW = 4;

/**
 * Hand-placed rows: triggers above the Worker, its bindings wrapped four to
 * a row below, and whatever runs behind a binding in a last row under its
 * parent.
 */
export const layoutGraph = (graph: Graph) => {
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
  for (let i = 0; i < bindings.length; i += PER_ROW) row(bindings.slice(i, i + PER_ROW));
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
