import { expect, test } from "bun:test";
import { binForKey, type ChartSpec, ChartView, readout, summary } from "./chart.ts";
import { renderView, sent } from "./render.test-util.ts";

const spec = (overrides: Partial<ChartSpec> = {}): ChartSpec => ({
  label: "Duration",
  unit: "duration",
  stacked: false,
  start: new Date(2026, 11, 31, 14, 0).getTime(),
  step: 600_000,
  bins: 3,
  partial: 2,
  series: [
    {
      name: "Half",
      color: "#fff",
      dashed: false,
      values: [1_000, null, 3_000],
      peaks: null,
      total: "2 ms",
    },
  ],
  limits: [],
  markers: [],
  compact: false,
  ...overrides,
});

const view = (chart: ChartSpec, active: number | null = null) =>
  renderView((h) => ChartView(h, { spec: chart, active, onPoint: () => sent, onFocus: sent }));

const text = (markup: string) =>
  markup
    .replace(/<[^>]+>/g, " ")
    .replace(/\s+/g, " ")
    .trim();

test("a chart takes keyboard focus and says what it holds in words", async () => {
  const markup = await view(spec());
  expect(markup).toContain('role="slider"');
  expect(markup).toContain('tabindex="0"');
  expect(markup).toContain(
    'aria-label="Duration, Dec 31, 14:00 to Dec 31, 14:30. Half: 2 ms, highest 3 ms."',
  );
  expect(markup).toContain('aria-valuemax="2"');
});

test("a bin reads out, and one with nothing counted says so rather than zero", async () => {
  expect(readout(spec(), 0)).toBe("Dec 31, 14:00 – 14:10. Half: 1 ms");
  expect(readout(spec(), 1)).toBe("Dec 31, 14:10 – 14:20. Half: nothing counted");
  expect(readout(spec(), 2)).toBe("Dec 31, 14:20 – 14:30, still filling. Half: 3 ms");
  expect(text(await view(spec(), 1))).toContain("Dec 31, 14:10 – 14:20 Half nothing counted");
});

test("a chart with nothing counted says so in words", () => {
  const empty = spec({ series: [{ ...spec().series[0]!, values: [null, null, null] }] });
  expect(summary(empty)).toContain("Nothing counted.");
});

test("one bin, limits and markers are drawn", async () => {
  const markup = await view(
    spec({
      unit: "bytes",
      bins: 1,
      partial: null,
      series: [{ ...spec().series[0]!, values: [1024 * 1024], total: null }],
      limits: [{ label: "Ceiling", value: 2 * 1024 * 1024 }],
      markers: [
        { time: spec().start + 60_000, label: "v2 deployed" },
        { time: 0, label: "long ago" },
      ],
    }),
    0,
  );
  expect(text(markup)).toContain("Ceiling 2 MiB");
  expect(text(markup)).toContain("v2 deployed");
  expect(text(markup)).not.toContain("long ago");
  expect(text(markup)).toContain("Half 1 MiB");
});

test("the arrow keys walk the bins and Escape puts the reading away", () => {
  expect(binForKey("ArrowLeft", null, 3)).toBe(2);
  expect(binForKey("ArrowLeft", 0, 3)).toBe(0);
  expect(binForKey("ArrowRight", null, 3)).toBe(0);
  expect(binForKey("ArrowRight", 2, 3)).toBe(2);
  expect(binForKey("Home", 2, 3)).toBe(0);
  expect(binForKey("End", 0, 3)).toBe(2);
  expect(binForKey("Escape", 1, 3)).toBeNull();
  // Keys with nothing to do are left to the page.
  expect(binForKey("Escape", null, 3)).toBeUndefined();
  expect(binForKey("Tab", 1, 3)).toBeUndefined();
  expect(binForKey("ArrowLeft", null, 0)).toBeUndefined();
});

test("a tooltip names in full only the series with a figure, and no more than fit", async () => {
  const instance = (n: number, value: number | null) => ({
    ...spec().series[0]!,
    name: `legacy-app-with-a-long-name.${n}`,
    values: [value, null, null],
    total: null,
  });
  const many = spec({
    unit: "bytes",
    // No legend, which names every series.
    compact: true,
    series: [instance(0, null), ...Array.from({ length: 10 }, (_, i) => instance(i + 1, 1))],
  });
  // The text, not the plot's label, which names every series too.
  const words = text(await view(many, 0));
  expect(words).toContain("legacy-app-with-a-long-name.8");
  expect(words).not.toContain("legacy-app-with-a-long-name.0");
  expect(words).not.toContain("legacy-app-with-a-long-name.9");
  expect(words).toContain("and 2 more");
  expect(text(await view(many, 1))).toContain("not measured");
});
