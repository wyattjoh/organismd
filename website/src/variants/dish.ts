// Where the cells sit in the dish. Units: the dish has radius 1, centre 0,0.
export interface Cell {
  readonly id: number;
  readonly name: string;
  readonly x: number;
  readonly y: number;
  readonly r: number;
  /** Where it split off, so it can grow out of its parent. */
  readonly fromX: number;
  readonly fromY: number;
}

export const names = [
  "shop", "blog", "api", "photos", "wiki", "chat",
  "feeds", "docs", "jobs", "games", "maps", "mail",
] as const;
const weights = [1.45, 0.95, 1.1, 0.8, 1.15, 0.85, 1, 0.75, 0.95, 0.8, 1.05, 0.8];

const settle = (cells: ReadonlyArray<Cell>): ReadonlyArray<Cell> => {
  const area = cells.reduce((sum, cell) => sum + weights[cell.id]! ** 2, 0);
  const unit = Math.min(0.345, Math.sqrt(0.56 / area));
  const placed = cells.map((cell) => ({ ...cell, r: weights[cell.id]! * unit }));
  for (let round = 0; round < 400; round++) {
    // Keep the whole crowd centred, the big cells counting for more.
    const mass = placed.reduce((sum, cell) => sum + cell.r ** 2, 0);
    const driftX = placed.reduce((sum, cell) => sum + cell.x * cell.r ** 2, 0) / mass;
    const driftY = placed.reduce((sum, cell) => sum + cell.y * cell.r ** 2, 0) / mass;
    for (const a of placed) {
      a.x = (a.x - driftX) * 0.997;
      a.y = (a.y - driftY) * 0.997;
      for (const b of placed) {
        if (a.id >= b.id) continue;
        const dx = b.x - a.x || 0.001;
        const dy = b.y - a.y || 0.001;
        const gap = Math.hypot(dx, dy);
        const overlap = (a.r + b.r) * 1.06 - gap;
        if (overlap <= 0) continue;
        const push = overlap / 2 / gap;
        a.x -= dx * push;
        a.y -= dy * push;
        b.x += dx * push;
        b.y += dy * push;
      }
      const reach = Math.hypot(a.x, a.y);
      const limit = 0.94 - a.r;
      if (reach > limit) {
        a.x *= limit / reach;
        a.y *= limit / reach;
      }
    }
  }
  // Shrink a crowd that did not find enough room, so no two cells ever touch.
  const fit = placed.reduce(
    (least, a) =>
      placed.reduce(
        (min, b) =>
          a.id < b.id ? Math.min(min, Math.hypot(b.x - a.x, b.y - a.y) / (a.r + b.r) / 1.02) : min,
        least,
      ),
    1,
  );
  // Rounded, so the server's and the browser's markup agree.
  const round = (n: number) => Math.round(n * 1000) / 1000;
  return placed.map((cell) => ({ ...cell, x: round(cell.x), y: round(cell.y), r: round(cell.r * fit) }));
};

export const divide = (cells: ReadonlyArray<Cell>, parentId: number): ReadonlyArray<Cell> => {
  const parent = cells.find((cell) => cell.id === parentId);
  const id = cells.length;
  if (parent === undefined || id >= names.length) return cells;
  const angle = id * 2.4;
  const child: Cell = {
    id,
    name: names[id]!,
    x: parent.x + Math.cos(angle) * 0.1,
    y: parent.y + Math.sin(angle) * 0.1,
    r: parent.r,
    fromX: parent.x,
    fromY: parent.y,
  };
  return settle([...cells, child]);
};

const first = settle([{ id: 0, name: names[0], x: 0, y: 0, r: 0.5, fromX: 0, fromY: 0 }]);
export const start = divide(divide(first, 0), 0);
