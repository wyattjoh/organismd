import { afterEach, beforeEach, expect, test } from "bun:test";
import {
  barsOf,
  formatBin,
  formatTick,
  formatValue,
  highestOf,
  highestStack,
  linePath,
  scaleOf,
  timeTicks,
  xOf,
} from "./chart-geometry.ts";

const zone = process.env.TZ;
beforeEach(() => {
  process.env.TZ = "UTC";
});
// Unset, `bun test` runs in UTC, which deleting it would not give back to the
// files that run after this one.
afterEach(() => {
  process.env.TZ = zone ?? "UTC";
});

test("a line breaks at every bin with nothing counted, and a zero is drawn", () => {
  expect(linePath([0, 10, null, 5, 5], 5, 10)).toBe("M10,100L30,0M70,50L90,50");
  // A figure alone is a dot, and no figure is nothing at all.
  expect(linePath([null, 10, null], 3, 10)).toBe("M50,0L50,0");
  expect(linePath([null, null], 2, 10)).toBe("");
  expect(linePath([5], 1, 10)).toBe("M50,50L50,50");
});

test("stacks rise part by part, and a bin with nothing has no bar", () => {
  const bars = barsOf(
    [
      [5, null, 0],
      [5, null, 10],
    ],
    3,
    10,
  );
  expect(bars.map(({ series, bin, y, height }) => [series, bin, y, height])).toEqual([
    [0, 0, 50, 50],
    [1, 0, 0, 50],
    [1, 2, 0, 100],
  ]);
  // One bin takes most of the plot, and one among thousands still shows.
  expect(barsOf([[1]], 1, 1)).toEqual([{ series: 0, bin: 0, x: 10, y: 0, width: 80, height: 100 }]);
  expect(barsOf([[1]], 1, 1_000)[0]!.height).toBeGreaterThan(0.5);
  expect(xOf(0, 1)).toBe(50);
});

test("the highest figure of lines and of stacks skips what wasn't counted", () => {
  expect(
    highestOf([
      [1, null],
      [null, 3],
    ]),
  ).toBe(3);
  expect(
    highestStack([
      [1, 2, null],
      [4, null, null],
    ]),
  ).toBe(5);
  expect(highestOf([[null]])).toBe(0);
  expect(highestStack([])).toBe(0);
});

test("a scale holds the data with round ticks in the unit it reads in", () => {
  const ticks = (highest: number, unit: Parameters<typeof scaleOf>[1]) =>
    scaleOf(highest, unit).ticks.map((value) => formatValue(unit, value));
  expect(ticks(1_830, "count")).toEqual(["0", "500", "1K", "1.5K", "2K"]);
  expect(ticks(3, "count")).toEqual(["0", "1", "2", "3"]);
  expect(ticks(41_000, "duration")).toEqual(["0", "20 ms", "40 ms", "60 ms"]);
  expect(ticks(512 * 1024 * 1024, "bytes")).toEqual(["0 MiB", "200 MiB", "400 MiB", "600 MiB"]);
  expect(ticks(62, "cpu")).toEqual(["0%", "20%", "40%", "60%", "80%"]);
  // With nothing to hold, the plot still has a height.
  expect(scaleOf(0, "count")).toEqual({ top: 1, ticks: [0, 1] });
  for (const unit of ["percent", "duration", "bytes"] as const) {
    expect(scaleOf(0, unit).top).toBeGreaterThan(0);
  }
  expect(formatValue("percent", 0.01)).toBe("<0.1%");
  expect(formatValue("percent", 0.25)).toBe("0.25%");
  expect(formatValue("duration", 850)).toBe("850 µs");
  expect(formatValue("duration", 2_500_000)).toBe("2.5 s");
});

test("the time axis marks round times of the viewer's own clock", () => {
  const labels = (start: number, hours: number) =>
    timeTicks(start, start + hours * 3_600_000).map(({ label }) => label);
  const start = Date.UTC(2026, 11, 30, 17, 40);
  expect(labels(start, 24)).toEqual(["18:00", "Dec 31", "06:00", "12:00"]);
  process.env.TZ = "America/Edmonton";
  expect(labels(start, 24)).toEqual(["12:00", "18:00", "Dec 31", "06:00"]);
  process.env.TZ = "Asia/Kolkata";
  const [first] = timeTicks(start, start + 86_400_000);
  expect(new Date(first!.time).getMinutes()).toBe(0);
  expect(first!.at).toBeGreaterThanOrEqual(0);
  process.env.TZ = "UTC";
  // Longer ranges mark midnights, a few of them.
  expect(labels(start, 7 * 24)).toEqual(["Dec 31", "Jan 2", "Jan 4", "Jan 6"]);
  expect(labels(start, 30 * 24).length).toBeLessThanOrEqual(5);
  expect(timeTicks(start, start)).toEqual([]);
});

test("a range of days is marked at local midnights through a clock change", () => {
  const zone = process.env.TZ;
  process.env.TZ = "America/New_York";
  try {
    // Clocks there went back on 1 November 2026, a day of 25 hours.
    const start = Date.UTC(2026, 9, 29, 12);
    const ticks = timeTicks(start, start + 7 * 24 * 3_600_000, 7);
    expect(ticks.map(({ label }) => label)).toEqual([
      "Oct 30",
      "Oct 31",
      "Nov 1",
      "Nov 2",
      "Nov 3",
      "Nov 4",
      "Nov 5",
    ]);
    expect(ticks.map(({ time }) => new Date(time).getHours())).toEqual([0, 0, 0, 0, 0, 0, 0]);
  } finally {
    if (zone === undefined) delete process.env.TZ;
    else process.env.TZ = zone;
  }
});

test("the two hours a clock change says alike are told apart", () => {
  const zone = process.env.TZ;
  process.env.TZ = "America/New_York";
  try {
    // Clocks there went back at 06:00 UTC on 1 November 2026.
    const first = Date.UTC(2026, 10, 1, 5);
    const hour = 3_600_000;
    expect(formatBin(first, hour)).toBe("Nov 1, 01:00 EDT – 01:00 EST");
    expect(formatBin(first + hour, hour)).toBe("Nov 1, 01:00 EST – 02:00 EST");
    expect(formatBin(first + 12 * hour, hour)).toBe("Nov 1, 12:00 – 13:00");
  } finally {
    if (zone === undefined) delete process.env.TZ;
    else process.env.TZ = zone;
  }
});

test("a bin names its times, with both dates across midnight", () => {
  expect(formatBin(Date.UTC(2026, 11, 31, 14, 20), 600_000)).toBe("Dec 31, 14:20 – 14:30");
  expect(formatBin(Date.UTC(2026, 11, 31, 23, 50), 600_000)).toBe("Dec 31, 23:50 – Jan 1, 00:00");
});

test("the ticks of a nearly idle share stay apart", () => {
  const labels = scaleOf(0.08, "cpu").ticks.map((tick) => formatTick("cpu", tick));
  expect(labels).toEqual(["0%", "0.02%", "0.04%", "0.06%", "0.08%"]);
});
