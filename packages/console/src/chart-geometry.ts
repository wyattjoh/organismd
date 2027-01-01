// The arithmetic of the console's charts: scales, round ticks, a time axis in
// the viewer's time zone, and where lines and stacked bars go. Bin `i` starts
// at `start + i * step`; a `null` is nothing counted, which draws nothing.

/**
 * What a chart's figures measure: a number of things, a percentage, a duration
 * in microseconds, bytes, or CPU as a percentage of one core.
 */
export type Unit = "count" | "percent" | "duration" | "bytes" | "cpu";

type Values = readonly (number | null)[];

const MIB = 1024 * 1024;

// One decimal, or two below 1, so that quarter steps read as they are.
const trim = (value: number) => {
  const places = value < 1 ? 100 : 10;
  return String(Math.round(value * places) / places);
};

// The unit a duration reads best in, by its size in microseconds.
const durationUnit = (us: number) =>
  us < 1_000
    ? { size: 1, name: "µs" }
    : us < 1_000_000
      ? { size: 1_000, name: "ms" }
      : us < 60_000_000
        ? { size: 1_000_000, name: "s" }
        : { size: 60_000_000, name: "min" };

/**
 * A figure in its unit, as short as it reads.
 */
export const formatValue = (unit: Unit, value: number): string => {
  if (unit === "count") {
    if (value >= 1_000_000) return `${trim(value / 1_000_000)}M`;
    return value >= 1_000 ? `${trim(value / 1_000)}K` : trim(value);
  }
  if (unit === "percent" || unit === "cpu") {
    // A share too small to round to a tenth is still not none.
    if (value > 0 && value < 0.1) return "<0.1%";
    return `${trim(value)}%`;
  }
  if (unit === "bytes") {
    return value >= 1024 * MIB ? `${trim(value / (1024 * MIB))} GiB` : `${trim(value / MIB)} MiB`;
  }
  if (value === 0) return "0";
  const { size, name } = durationUnit(value);
  return `${trim(value / size)} ${name}`;
};

/**
 * A y axis's figure: as {@link formatValue}, but a share keeps the figures that
 * tell small ticks apart.
 */
export const formatTick = (unit: Unit, value: number): string =>
  unit === "percent" || unit === "cpu"
    ? `${Number(value.toPrecision(3))}%`
    : formatValue(unit, value);

/**
 * A y axis from 0: its top, and round values up to it.
 */
export type Scale = { top: number; ticks: number[] };

/**
 * A scale that holds `highest` with about four round steps, round in the unit
 * the figures read in. With nothing to hold it still has a height.
 */
export const scaleOf = (highest: number, unit: Unit): Scale => {
  // What one whole step is counted in.
  const size =
    unit === "duration"
      ? durationUnit(highest).size
      : unit === "bytes"
        ? highest >= 1024 * MIB
          ? 1024 * MIB
          : MIB
        : 1;
  const max = highest > 0 ? highest / size : 1;
  const raw = max / 4;
  const power = 10 ** Math.floor(Math.log10(raw));
  const nice = [1, 2, 2.5, 5, 10].map((factor) => factor * power).find((step) => step >= raw)!;
  // There is no half an invocation.
  const step = unit === "count" ? Math.max(1, Math.ceil(nice)) : nice;
  const steps = Math.max(1, Math.ceil(max / step - 1e-9));
  // Cleared of the error a fraction of a step gathers.
  const ticks = Array.from(
    { length: steps + 1 },
    (_, i) => Number((i * step).toPrecision(12)) * size,
  );
  return { top: ticks.at(-1)!, ticks };
};

/**
 * The highest figure in any of these, or 0 with none.
 */
export const highestOf = (series: readonly Values[]): number =>
  series.reduce(
    (highest, values) => values.reduce<number>((max, value) => Math.max(max, value ?? 0), highest),
    0,
  );

/**
 * The height of the tallest stack of these.
 */
export const highestStack = (series: readonly Values[]): number => {
  const sums: number[] = [];
  for (const values of series) {
    values.forEach((value, bin) => (sums[bin] = (sums[bin] ?? 0) + (value ?? 0)));
  }
  return highestOf([sums]);
};

/** The middle of bin `bin` across a plot 100 wide. */
export const xOf = (bin: number, bins: number): number => ((bin + 0.5) / bins) * 100;

/** A value's distance from the top of a plot 100 high. */
export const yOf = (value: number, top: number): number => 100 - Math.min(value / top, 1) * 100;

const round = (value: number) => Math.round(value * 1_000) / 1_000;

/**
 * A line through each run of bins with a figure, broken at each without. A
 * figure alone is a line of no length, which a round cap draws as a dot.
 */
export const linePath = (values: Values, bins: number, top: number): string => {
  const runs: string[][] = [];
  let run: string[] | undefined;
  values.forEach((value, bin) => {
    if (value === null) {
      run = undefined;
      return;
    }
    if (run === undefined) runs.push((run = []));
    run.push(`${round(xOf(bin, bins))},${round(yOf(value, top))}`);
  });
  return runs
    .map((points) => `M${(points.length === 1 ? [points[0], points[0]] : points).join("L")}`)
    .join("");
};

/**
 * The bins with a figure and none beside it, which a line alone hardly shows.
 */
export const loneBins = (values: Values): number[] =>
  values.flatMap((value, bin) =>
    value !== null && (values[bin - 1] ?? null) === null && (values[bin + 1] ?? null) === null
      ? [bin]
      : [],
  );

/** One part of a bin's stacked bar, in a plot 100 wide and high. */
export type Bar = {
  series: number;
  bin: number;
  x: number;
  y: number;
  width: number;
  height: number;
};

// The share of a bin its bar takes, and the least height that still shows.
const BAR = 0.8;
const LEAST = 0.8;

/**
 * The parts of each bin's stack, the first series at the bottom. A bin or part
 * with nothing has none.
 */
export const barsOf = (series: readonly Values[], bins: number, top: number): Bar[] => {
  const bars: Bar[] = [];
  const width = (100 / bins) * BAR;
  for (let bin = 0; bin < bins; bin++) {
    let below = 100;
    series.forEach((values, index) => {
      const value = values[bin];
      if (value === null || value === undefined || value <= 0) return;
      const height = Math.max((value / top) * 100, LEAST);
      below -= height;
      bars.push({
        series: index,
        bin,
        x: round(xOf(bin, bins) - width / 2),
        y: round(Math.max(below, 0)),
        width: round(width),
        height: round(height),
      });
    });
  }
  return bars;
};

/** A labelled time across the x axis, `at` of the way along it. */
export type TimeTick = { time: number; at: number; label: string };

const day = (time: number) =>
  new Date(time).toLocaleDateString("en-US", { month: "short", day: "numeric" });

const clock = (time: number) =>
  new Date(time).toLocaleTimeString("en-US", {
    hour: "2-digit",
    minute: "2-digit",
    hourCycle: "h23",
  });

/** A time in the viewer's own time zone, with its date. */
export const formatTime = (time: number): string => `${day(time)}, ${clock(time)}`;

const HOUR = 3_600_000;

const offset = (time: number) => new Date(time).getTimezoneOffset();

const zone = (time: number) =>
  new Intl.DateTimeFormat("en-US", { timeZoneName: "short" })
    .formatToParts(time)
    .find(({ type }) => type === "timeZoneName")!.value;

/** The time a bin spans, in the viewer's own time zone. */
export const formatBin = (start: number, step: number): string => {
  const end = start + step;
  // Within an hour of a clock change, a time alone may be said twice.
  const changing = offset(start - HOUR) !== offset(end + HOUR);
  const named = (time: number, text: string) => (changing ? `${text} ${zone(time)}` : text);
  const to = day(start) === day(end) ? clock(end) : formatTime(end);
  return `${named(start, formatTime(start))} – ${named(end, to)}`;
};

const HOURS = [1, 2, 3, 4, 6, 12];
const DAYS = [1, 2, 5, 7, 14, 30];

/**
 * At most `most` round times of the viewer's own clock between `start` and
 * `end`: whole hours, or midnights once the range is days long.
 */
export const timeTicks = (start: number, end: number, most = 5): TimeTick[] => {
  if (end <= start) return [];
  const from = new Date(start);
  // Local calendar days, so that a day a clock change shortens stays one day.
  const at = (days: number, hour: number) =>
    new Date(from.getFullYear(), from.getMonth(), from.getDate() + days, hour).getTime();
  const days = Math.ceil((end - start) / 86_400_000) + 1;
  const within = (times: number[]) =>
    [...new Set(times)].filter((time) => time >= start && time <= end);
  const spread = (time: number) => (time - start) / (end - start);
  for (const hours of HOURS) {
    const times = within(
      Array.from({ length: days }, (_, k) =>
        Array.from({ length: 24 / hours }, (__, i) => at(k, i * hours)),
      ).flat(),
    );
    if (times.length > most) continue;
    return times.map((time) => ({
      time,
      at: spread(time),
      label: new Date(time).getHours() === 0 ? day(time) : clock(time),
    }));
  }
  const midnights = within(Array.from({ length: days }, (_, k) => at(k, 0)));
  const every = DAYS.find((n) => Math.ceil(midnights.length / n) <= most) ?? DAYS.at(-1)!;
  return midnights
    .filter((_, i) => (midnights.length - 1 - i) % every === 0)
    .map((time) => ({ time, at: spread(time), label: day(time) }));
};
