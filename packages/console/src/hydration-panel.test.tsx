import { expect, test } from "bun:test";
import { renderToStaticMarkup } from "react-dom/server";
import * as Schema from "effect/Schema";
import { HydrationPanel } from "./hydration-panel.tsx";
import { fixtureStatus } from "./fixture.ts";
import { CelldView, Status, type CellHydration } from "./status.ts";

const MiB = 1024 * 1024;
const NOW = 1_792_000_000_000;

const text = (markup: string) =>
  markup
    .replace(/<[^>]+>/g, " ")
    .replace(/\s+/g, " ")
    .trim();

const cell = (overrides: Partial<CellHydration>): CellHydration => ({
  cell: "Filler:2357e3df",
  status: "hydrating",
  startedAt: NOW - 125_000,
  restoreObjects: 1785,
  restoreBytes: 7.9 * 1024 * MiB,
  rateMbps: 16,
  completed: null,
  loadedRatio: 0.314,
  ...overrides,
});

const rows = (cells: CellHydration[]) =>
  text(renderToStaticMarkup(<HydrationPanel cells={cells} now={NOW} />));

test("a hydrating cell shows its size, objects, status, time since its restore and rate", () => {
  const shown = rows([cell({})]);
  expect(shown).toContain("Cell hydration");
  expect(shown).toContain("Cell Size Objects Status Loaded Elapsed Rate");
  expect(shown).toContain("Filler:2357e3df 7.90 GiB 1785 Hydrating 31% 2m 5s 16 MiB/s");
});

test("a complete cell shows the time since its restore and its summary with celld's fill time", () => {
  const shown = rows([
    cell({
      status: "complete",
      restoreBytes: 600 * MiB,
      restoreObjects: 12,
      completed: { pages: 344_471, faults: 1_204, steps: 1_346, elapsedMs: 1_110_000 },
      loadedRatio: 1,
      startedAt: NOW - 3_600_000,
    }),
  ]);
  expect(shown).toContain("Filler:2357e3df 600 MiB 12 Complete 100% 1h 0m 16 MiB/s");
  expect(shown).toContain("Filled in 18m 30s · 344471 pages · 1204 faults · 1346 steps");
  expect(shown).not.toMatch(/stopped|longer than|under 50%/i);
});

test("a cell closed before its fill finished shows it closed without a warning", () => {
  const shown = rows([
    cell({ status: "closed", startedAt: NOW - 111 * 60_000, loadedRatio: null }),
  ]);
  expect(shown).toContain("Filler:2357e3df 7.90 GiB 1785 Closed — 1h 51m 16 MiB/s");
  expect(shown).not.toMatch(/stopped|longer than|under 50%/i);
});

test("a disabled cell shows hydration off", () => {
  const shown = rows([
    cell({ status: "disabled", rateMbps: 0, startedAt: NOW - 7_200_000, loadedRatio: 0.62 }),
  ]);
  expect(shown).toContain("Filler:2357e3df 7.90 GiB 1785 Disabled 62% 2h 0m off");
  expect(shown).not.toContain("under 50%");
});

test("a stopped cell shows it stopped", () => {
  const shown = rows([cell({ status: "stopped", rateMbps: 4, startedAt: NOW - 42_000 })]);
  expect(shown).toContain("Filler:2357e3df 7.90 GiB 1785 Stopped 31% 42s 4 MiB/s");
  expect(shown).toContain("Hydration stopped");
});

test("a cell hydrating longer than 15 minutes warns", () => {
  expect(rows([cell({ startedAt: NOW - 14 * 60_000 })])).not.toContain("longer than");
  const shown = rows([cell({ startedAt: NOW - 16 * 60_000 })]);
  expect(shown).toContain("Hydrating 31% 16m 0s 16 MiB/s");
  // celld logs no fill start, so the clock runs from the restore and counts
  // a wait behind the Node's other fills.
  expect(shown).toContain(
    "Hydrating longer than 15 minutes since its restore, including any wait behind other fills on the Node",
  );
});

test("a disabled cell under half loaded warns", () => {
  const shown = rows([cell({ status: "disabled", rateMbps: 0, loadedRatio: 0.12 })]);
  expect(shown).toContain("Disabled 12%");
  expect(shown).toContain("Hydration off with under 50% loaded");
});

test("a cell whose file organismd can't read shows no percent loaded", () => {
  expect(rows([cell({ loadedRatio: null })])).toContain("Hydrating — 2m 5s");
  const { loadedRatio: _, ...older } = cell({});
  expect(rows([older])).toContain("Hydrating — 2m 5s");
});

test("a Node without paged cells shows no hydration panel", () => {
  expect(rows([])).toBe("");
});

test("the status Schema keeps each cell's hydration, and an older organismd decodes without it", () => {
  const celld = {
    ownedCells: 1,
    rssBytes: 1,
    version: null,
    error: null,
  };
  const hydration = [
    cell({ status: "complete", completed: { pages: 1, faults: 0, steps: 1, elapsedMs: 5 } }),
  ];
  const decoded = Schema.decodeUnknownSync(CelldView)({ ...celld, hydration });
  expect(decoded.hydration).toEqual(hydration);
  expect(Schema.decodeUnknownSync(CelldView)(celld).hydration).toBeUndefined();

  const blog = Schema.decodeUnknownSync(Status)(fixtureStatus).apps.find(
    (app) => app.name === "blog-91be",
  );
  const statuses = blog?.nodes.flatMap((node) => node.celld?.hydration ?? []).map((c) => c.status);
  expect(statuses?.toSorted()).toEqual(["closed", "complete", "disabled", "hydrating", "stopped"]);
});
