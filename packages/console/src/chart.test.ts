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
      name: "Median",
      color: "#fff",
      stroke: "solid",
      values: [1_000, null, 3_000],
      peaks: null,
      total: "2 ms",
    },
  ],
  limits: [],
  since: null,
  markers: [],
  compact: false,
  ...overrides,
});

test("a series with peaks is described by its peak alone", () => {
  const [series] = spec().series;
  const words = summary(
    spec({ series: [{ ...series!, peaks: [1_000, null, 9_000], total: "peak 9 ms" }] }),
  );
  expect(words).toContain("Median: peak 9 ms.");
  expect(words).not.toContain("highest");
});

const view = (chart: ChartSpec, active: number | null = null, width?: number) =>
  renderView((h) =>
    ChartView(h, {
      spec: chart,
      active,
      onPoint: () => sent,
      onFocus: sent,
      ...(width === undefined ? {} : { width }),
    }),
  );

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
    'aria-label="Duration, Dec 31, 14:00 to Dec 31, 14:30. Median: 2 ms, highest 3 ms."',
  );
  expect(markup).toContain('aria-valuemax="2"');
});

test("a bin reads out, and one with nothing counted says so rather than zero", async () => {
  expect(readout(spec(), 0)).toBe("Dec 31, 14:00 – 14:10. Median: 1 ms");
  expect(readout(spec(), 1)).toBe("Dec 31, 14:10 – 14:20. Median: nothing counted");
  expect(readout(spec(), 2)).toBe("Dec 31, 14:20 – 14:30, still filling. Median: 3 ms");
  expect(text(await view(spec(), 1))).toContain("Dec 31, 14:10 – 14:20 Median nothing counted");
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
        { time: spec().start + 60_000, label: "v2" },
        { time: 0, label: "long ago" },
      ],
    }),
    0,
  );
  expect(text(markup)).toContain("Ceiling 2 MiB");
  // Named in the bin's reading rather than beside the line, where names collide.
  expect(text(markup)).toContain("Deploy: v2 at Dec 31, 14:01");
  expect(text(markup)).not.toContain("long ago");
  expect(markup).toContain("1 deploy marked");
  expect(text(markup)).toContain("Median 1 MiB");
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

test("deploys in one bin are one line, each named in the reading, even of one Version", async () => {
  const marked = spec({
    markers: [
      { time: spec().start + 60_000, label: "v2" },
      { time: spec().start + 90_000, label: "v2" },
    ],
  });
  expect(readout(marked, 0)).toContain("Deploy: v2 at Dec 31, 14:01. Deploy: v2 at Dec 31, 14:01");
  const markup = await view(marked);
  expect(markup.match(/border-dashed border-soft/g)).toHaveLength(1);
  expect(markup).toContain("2 deploys marked");
});

test("deploy lines nearer than a few pixels are drawn as one, across bins too", async () => {
  const dense = spec({
    bins: 180,
    partial: null,
    markers: Array.from({ length: 50 }, (_, i) => ({
      time: spec().start + i * 600_000,
      label: `v${i}`,
    })),
  });
  const markup = await view(dense);
  // 50 bins of 180 hold one each: 1.4 px apart in a plot 250 wide.
  expect(markup.match(/border-dashed border-soft/g)).toHaveLength(10);
  expect(markup).toContain("50 deploys marked");
  // A wider plot tells them all apart.
  expect((await view(dense, null, 1_200)).match(/border-dashed border-soft/g)).toHaveLength(50);
});

test("a figure with none beside it is a dot, drawn over the deploy lines", async () => {
  const series = { ...spec().series[0]!, values: [null, 1_000, null] };
  const alone = spec({
    series: [series],
    markers: [{ time: spec().start + 600_000, label: "v2" }],
  });
  const markup = await view(alone);
  const dot = markup.indexOf("size-1.5");
  expect(dot).toBeGreaterThan(markup.indexOf("border-dashed border-soft"));
  expect(markup.match(/size-1\.5/g)).toHaveLength(1);
  // A line shows itself.
  const line = spec({ series: [{ ...series, values: [null, 1_000, 2_000] }] });
  expect(await view(line)).not.toContain("size-1.5");
});

test("the stretch before anything was kept reads as no data, not as nothing counted", async () => {
  const young = spec({
    bins: 6,
    partial: null,
    since: spec().start + 3 * 600_000,
    series: [{ ...spec().series[0]!, values: [null, null, null, 1_000, null, 3_000] }],
  });
  expect(readout(young, 0)).toEndWith("Median: no data");
  expect(readout(young, 4)).toEndWith("Median: nothing counted");
  expect(summary(young)).toContain("No data before Dec 31, 14:30");
  expect(text(await view(young))).toContain("No data");
});
