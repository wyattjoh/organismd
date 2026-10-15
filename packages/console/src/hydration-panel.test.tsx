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
  ...overrides,
});

const rows = (cells: CellHydration[]) =>
  text(renderToStaticMarkup(<HydrationPanel cells={cells} now={NOW} />));

test("a hydrating cell shows its size, objects, status, time since its restore and rate", () => {
  const shown = rows([cell({})]);
  expect(shown).toContain("D1 hydration");
  expect(shown).toContain("Cell Size Objects Status Elapsed Rate");
  expect(shown).toContain("Filler:2357e3df 7.90 GiB 1785 Hydrating 2m 5s 16 MiB/s");
});

test("a complete cell shows celld's elapsed time and its summary", () => {
  const shown = rows([
    cell({
      status: "complete",
      restoreBytes: 600 * MiB,
      restoreObjects: 12,
      completed: { pages: 344_471, faults: 1_204, steps: 1_346, elapsedMs: 1_110_000 },
    }),
  ]);
  expect(shown).toContain("Filler:2357e3df 600 MiB 12 Complete 18m 30s 16 MiB/s");
  expect(shown).toContain("344471 pages · 1204 faults · 1346 steps");
});

test("a disabled cell shows hydration off", () => {
  const shown = rows([cell({ status: "disabled", rateMbps: 0, startedAt: NOW - 7_200_000 })]);
  expect(shown).toContain("Filler:2357e3df 7.90 GiB 1785 Disabled 2h 0m off");
});

test("a stopped cell shows it stopped", () => {
  const shown = rows([cell({ status: "stopped", rateMbps: 4, startedAt: NOW - 42_000 })]);
  expect(shown).toContain("Filler:2357e3df 7.90 GiB 1785 Stopped 42s 4 MiB/s");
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
  expect(statuses?.toSorted()).toEqual(["complete", "disabled", "hydrating", "stopped"]);
});
