// The public shape of an App's metrics, organismd's
// `GET /apps/{name}/metrics` cut down to what the Metrics page draws.
import * as Effect from "effect/Effect";
import * as Schema from "effect/Schema";

/**
 * The ranges a viewer may ask for.
 */
export const MetricsRange = Schema.Literals(["24h", "7d", "30d"]);

/**
 * Decoded type of {@link MetricsRange}.
 */
export type MetricsRange = typeof MetricsRange.Type;

const MINUTE = 60_000;
const HOUR = 60 * MINUTE;

/**
 * How each range is cut: bins of `step` milliseconds, aligned to UTC
 * multiples of it, the newest holding the time of the read.
 */
export const BINS: Record<MetricsRange, { step: number; bins: number }> = {
  "24h": { step: 10 * MINUTE, bins: 144 },
  "7d": { step: HOUR, bins: 168 },
  "30d": { step: 4 * HOUR, bins: 180 },
};

// A range's bins, and the one before them that a range of hours may reach into.
const MAX_BINS = 181;

/**
 * The Versions drawn by name; the rest are `other`.
 */
export const VERSIONS_NAMED = 4;

/**
 * The most Instances a frame holds, those heard from most recently.
 */
export const INSTANCES_KEPT = 32;

/**
 * The error types named in a frame; the rest are `other`.
 */
export const ERROR_TYPES_KEPT = 20;

// What is read of an answer: names longer than this, and entries past these
// counts, don't reach viewers.
const NAME_KEPT = 128;
const POINTS_READ = 1_500;
const BUCKETS_READ = 600;
const INSTANCE_ENTRIES_READ = 1_024;
// Distinct Workers, and Worker and Version pairs, kept apart; past these they
// still count, under no name and under `other`.
const WORKERS_KEPT = 128;
const PAIRS_KEPT = 1_024;

const OTHER = "other";
const UNNAMED = "";

// An error's type is App text, so it is held to organismd's own rule again
// here: the outcomes workerd can report but `ok`, an error status, `other`, or
// what looks like an error class's name, which JavaScript's and the DOM's own
// names all do. Anything else is `other`.
export const ERROR_OUTCOMES = [
  "unknown",
  "exception",
  "exceededCpu",
  "killSwitch",
  "daemonDown",
  "scriptNotFound",
  "canceled",
  "exceededMemory",
  "loadShed",
  "responseStreamDisconnected",
  "internalError",
  "exceededWallTime",
  "aborted",
] as const;
export const HTTP_ERROR = "HTTP 5xx";
const NAMED_ERRORS = new Set<string>([...ERROR_OUTCOMES, HTTP_ERROR, OTHER]);
const CLASS_NAME = /^(?=[A-Z])[A-Za-z]*(?:Error|Exception)$/;
const CLASS_NAME_KEPT = 40;
// The generated router is never drawn, and counting it would count a request
// it passes on twice.
const ROUTER = "organism-router";

const TRIGGERS = ["http", "service", "queue", "cron", "other"] as const;
const STATUSES = ["1xx", "2xx", "3xx", "4xx", "5xx", "none"] as const;
// The histograms' buckets per doubling: `2 ^ scale`.
const PER_DOUBLING = 8;
// The bucket of the longest duration organismd records, 24 h in microseconds.
const LAST_BUCKET = Math.ceil(Math.log2(24 * HOUR * 1_000) * PER_DOUBLING) - 1;

const Name = Schema.String.check(Schema.isMaxLength(NAME_KEPT));
const Time = Schema.Int.check(Schema.isBetween({ minimum: 0, maximum: 8_640_000_000_000_000 }));
const Count = Schema.Int.check(Schema.isGreaterThanOrEqualTo(0));
const Figure = Schema.Finite.check(
  Schema.isBetween({ minimum: 0, maximum: Number.MAX_SAFE_INTEGER }),
);
// organismd counts in `u32`, so no sum of an answer's counts stops being a
// safe integer.
const Counted32 = Count.check(Schema.isLessThanOrEqualTo(0xffff_ffff));

/**
 * A figure for each bin, `null` where nothing is known.
 */
export const Bins = Schema.Array(Schema.NullOr(Figure)).check(Schema.isMaxLength(MAX_BINS));

/**
 * Decoded type of {@link Bins}.
 */
export type Bins = typeof Bins.Type;

const Percentiles = {
  p50: Schema.NullOr(Figure),
  p90: Schema.NullOr(Figure),
  p99: Schema.NullOr(Figure),
};

const Counted = <const Names extends readonly string[]>(names: Names) =>
  Schema.Array(Schema.Struct({ name: Schema.Literals(names), count: Bins })).check(
    Schema.isMaxLength(names.length),
  );

/**
 * An Instance's CPU (percent of one core) or memory (bytes) in each bin.
 */
export const Gauge = Schema.Struct({ mean: Bins, max: Bins });

/**
 * One Instance's CPU and memory over the range.
 */
export const MetricsInstance = Schema.Struct({
  id: Name,
  version: Name,
  ceilingMb: Schema.NullOr(Figure),
  /** When it was last measured, finer than its bins. */
  last: Time,
  cpu: Gauge,
  memory: Gauge,
});

/**
 * Decoded type of {@link MetricsInstance}.
 */
export type MetricsInstance = typeof MetricsInstance.Type;

// An error type as viewers see it. There is no place for a message.
const ErrorType = Schema.Struct({
  name: Schema.String.check(Schema.isMaxLength(CLASS_NAME_KEPT)),
  count: Count,
});

/**
 * An App's figures over a range, of all its Workers or one, as viewers see
 * them. Bin `i` starts at `start + i * step`; durations are microseconds. A
 * bin nothing is known of is `null` in every series; an idle one is 0 in the
 * counts, and `null` in the percentiles.
 */
export const MetricsFigures = Schema.Struct({
  recording: Schema.Boolean,
  start: Time,
  step: Time,
  bins: Count.check(Schema.isLessThanOrEqualTo(MAX_BINS)),
  /** The bin still filling, if any. */
  partial: Schema.NullOr(Count),
  /**
   * organismd keeps figures from here to the range's end, if it says: a bin
   * before it has no data, and one after it without a count was idle.
   */
  since: Schema.NullOr(Time),
  /** False while some of the figures organismd stored are missing. */
  complete: Schema.Boolean,
  /** Whether some of those are left out, rather than still being loaded. */
  leftOut: Schema.Boolean,
  /** Whether a running Instance has no way to be recorded, though the App is. */
  unrecorded: Schema.Boolean,
  dropped: Schema.Struct({ batches: Count, exporter: Schema.Boolean }),
  total: Schema.Struct({
    count: Schema.NullOr(Count),
    errors: Schema.NullOr(Count),
    ...Percentiles,
  }),
  count: Bins,
  errors: Bins,
  p50: Bins,
  p90: Bins,
  p99: Bins,
  /** The most used Versions first, then `other`. */
  versions: Schema.Array(Schema.Struct({ name: Name, count: Bins })).check(
    Schema.isMaxLength(VERSIONS_NAMED + 1),
  ),
  /** Only the triggers that were seen. */
  triggers: Counted(TRIGGERS),
  /** Only the status classes that were seen. */
  statuses: Counted(STATUSES),
  /** The App's, whichever Worker is asked for. */
  instances: Schema.Array(MetricsInstance).check(Schema.isMaxLength(INSTANCES_KEPT)),
  /** How many Instances have figures, more than are held past the most. */
  instanceCount: Count,
  /**
   * The App's errors by type, most first, whichever Worker is asked for, or
   * `null` from an organismd that doesn't keep them.
   */
  errorTypes: Schema.NullOr(
    Schema.Array(ErrorType).check(Schema.isMaxLength(ERROR_TYPES_KEPT + 1)),
  ),
});

/**
 * Decoded type of {@link MetricsFigures}.
 */
export type MetricsFigures = typeof MetricsFigures.Type;

/**
 * What stands in for an answer longer than is read.
 */
export const OVERSIZED: unique symbol = Symbol("oversized metrics answer");

/**
 * What stands in for the answer of an organismd from before the range asked
 * for.
 */
export const NO_RANGE: unique symbol = Symbol("unsupported metrics range");

/**
 * The range a page's address asks for, 24 hours unless it names another.
 */
export const rangeOf = (value: string | undefined): MetricsRange =>
  Schema.is(MetricsRange)(value) ? value : "24h";

/**
 * Whether figures were read, can't be from this organismd, not at all or not
 * over this range, are too much to read, or couldn't be read yet.
 */
export const MetricsStatus = Schema.Literals([
  "ready",
  "unsupported",
  "no-range",
  "oversized",
  "waiting",
  "failed",
]);

/**
 * Decoded type of {@link MetricsStatus}.
 */
export type MetricsStatus = typeof MetricsStatus.Type;

/**
 * The figures a viewer asked for, replacing the ones before; `metrics` is
 * `null` unless `state` is `ready`.
 */
export const Metrics = Schema.Struct({
  type: Schema.Literal("metrics"),
  app: Schema.String,
  worker: Schema.NullOr(Schema.String),
  range: MetricsRange,
  state: MetricsStatus,
  metrics: Schema.NullOr(MetricsFigures),
  /** When the figures were read, `null` without any. */
  readAt: Schema.NullOr(Time),
  /** Whether a read since has failed, leaving these. */
  stale: Schema.Boolean,
});

/**
 * Decoded type of {@link Metrics}.
 */
export type Metrics = typeof Metrics.Type;

/**
 * What a viewer follows: an App's figures over a range, of all its Workers
 * or one.
 */
export type MetricsTarget = { app: string; worker: string | null; range: MetricsRange };

// What organismd answers, as far as it is read. Decoding drops every other
// field, `errors.messages` among them: messages are for admins, and this is
// where they stop.
const Tally = Schema.optionalKey(Schema.Record(Schema.String, Counted32));
const Point = Schema.Struct({
  t: Time,
  count: Schema.optionalKey(Counted32),
  errors: Schema.optionalKey(Counted32),
  triggers: Tally,
  statuses: Tally,
  duration: Schema.optionalKey(
    Schema.Struct({
      zero: Schema.optionalKey(Counted32),
      buckets: Schema.optionalKey(Schema.Array(Schema.Tuple([Schema.Int, Counted32]))),
    }),
  ),
});

const Reading = Schema.optionalKey(Schema.NullOr(Schema.Struct({ mean: Figure, max: Figure })));

const Answer = Schema.Struct({
  app: Schema.String,
  range: MetricsRange,
  end: Time,
  recording: Schema.Boolean,
  since: Schema.optionalKey(Schema.NullOr(Time)),
  complete: Schema.optionalKey(Schema.Boolean),
  leftOut: Schema.optionalKey(Schema.Boolean),
  unrecorded: Schema.optionalKey(Schema.Boolean),
  histogram: Schema.Struct({ scale: Schema.Literal(3), unit: Schema.Literal("us") }),
  dropped: Schema.Struct({ batches: Count, exporter: Schema.Boolean }),
  errors: Schema.optionalKey(
    Schema.Struct({
      // Summed over the range's hours, so past a `u32`.
      types: Schema.Array(Schema.Struct({ type: Schema.String, count: Count })),
    }),
  ),
  series: Schema.Array(
    Schema.Struct({ worker: Schema.String, version: Schema.String, points: Schema.Array(Point) }),
  ),
  instances: Schema.optionalKey(
    Schema.Array(
      Schema.Struct({
        instance: Schema.String,
        version: Schema.String,
        ceilingMb: Schema.optionalKey(Schema.NullOr(Figure)),
        points: Schema.Array(Schema.Struct({ t: Time, cpu: Reading, memory: Reading })),
      }),
    ),
  ),
});

type Answer = typeof Answer.Type;

// What was counted in one bin.
type Cell = {
  count: number;
  errors: number;
  triggers: number[];
  statuses: number[];
  zero: number;
  buckets: Map<number, number>;
};

type Series = { worker: string; version: string; cells: (Cell | undefined)[] };

/**
 * An answer held by bin, from which the figures of all Workers or one are
 * made. Much smaller than the answer.
 */
export type MetricsReading = Pick<
  MetricsFigures,
  | "recording"
  | "start"
  | "step"
  | "bins"
  | "partial"
  | "since"
  | "complete"
  | "leftOut"
  | "unrecorded"
  | "dropped"
  | "instances"
  | "instanceCount"
  | "errorTypes"
> & { series: Series[] };

const emptyCell = (): Cell => ({
  count: 0,
  errors: 0,
  triggers: TRIGGERS.map(() => 0),
  statuses: STATUSES.map(() => 0),
  zero: 0,
  buckets: new Map(),
});

const addBucket = (cell: Cell, index: number, count: number) =>
  cell.buckets.set(index, (cell.buckets.get(index) ?? 0) + count);

const addCell = (into: Cell, from: Cell) => {
  into.count += from.count;
  into.errors += from.errors;
  from.triggers.forEach((count, index) => (into.triggers[index]! += count));
  from.statuses.forEach((count, index) => (into.statuses[index]! += count));
  into.zero += from.zero;
  for (const [index, count] of from.buckets) addBucket(into, index, count);
};

const addPoint = (cell: Cell, point: typeof Point.Type) => {
  cell.count += point.count ?? 0;
  cell.errors += point.errors ?? 0;
  TRIGGERS.forEach((name, index) => (cell.triggers[index]! += point.triggers?.[name] ?? 0));
  STATUSES.forEach((name, index) => (cell.statuses[index]! += point.statuses?.[name] ?? 0));
  cell.zero += point.duration?.zero ?? 0;
  for (const [index, count] of point.duration?.buckets?.slice(0, BUCKETS_READ) ?? []) {
    // The indexes a duration of 1 us to 24 h has; any other is dropped.
    if (index >= -1 && index <= LAST_BUCKET) addBucket(cell, index, count);
  }
};

// The value at the `percentile`th percentile, as organismd's histogram gives
// it: the geometric middle of the bucket holding it.
const percentile = (cell: Cell | undefined, percent: number): number | null => {
  if (cell === undefined) return null;
  const count = [...cell.buckets.values()].reduce((sum, value) => sum + value, cell.zero);
  if (count === 0) return null;
  const rank = Math.max(1, Math.ceil((percent / 100) * count));
  let seen = cell.zero;
  if (rank <= seen) return 0;
  for (const [index, held] of [...cell.buckets].sort(([a], [b]) => a - b)) {
    seen += held;
    if (rank <= seen) return Math.round(2 ** ((index + 0.5) / PER_DOUBLING));
  }
  return null;
};

const percentiles = (cell: Cell | undefined) => ({
  p50: percentile(cell, 50),
  p90: percentile(cell, 90),
  p99: percentile(cell, 99),
});

type Window = { start: number; step: number; bins: number };

// The bin holding `time`, or `undefined` outside the range.
const binOf = ({ start, step, bins }: Window, time: number) => {
  const bin = Math.floor((time - start) / step);
  return bin >= 0 && bin < bins ? bin : undefined;
};

const seriesOf = (answer: Answer, window: Window): Series[] => {
  const pairs = new Map<string, Series>();
  const workers = new Set<string>();
  const seriesFor = (worker: string, version: string) => {
    const key = JSON.stringify([worker, version]);
    let series = pairs.get(key);
    if (series === undefined) {
      series = { worker, version, cells: Array.from({ length: window.bins }) };
      pairs.set(key, series);
    }
    return series;
  };
  // The most recently counted first, so that names past the limits are those of
  // Workers and Versions since gone. The answer's size bounds how many.
  const latest = ({ points }: Answer["series"][number]) => points.at(-1)?.t ?? 0;
  for (const entry of answer.series.toSorted((a, b) => latest(b) - latest(a))) {
    if (entry.worker === ROUTER) continue;
    let worker = entry.worker.length > NAME_KEPT ? UNNAMED : entry.worker;
    if (!workers.has(worker)) {
      if (workers.size >= WORKERS_KEPT) worker = UNNAMED;
      workers.add(worker);
    }
    let version = entry.version.length > NAME_KEPT ? OTHER : entry.version;
    if (pairs.size >= PAIRS_KEPT && !pairs.has(JSON.stringify([worker, version]))) version = OTHER;
    for (const point of entry.points.slice(-POINTS_READ)) {
      const bin = binOf(window, point.t);
      if (bin === undefined || (point.count ?? 0) === 0) continue;
      addPoint((seriesFor(worker, version).cells[bin] ??= emptyCell()), point);
    }
  }
  return [...pairs.values()];
};

type Samples = { sum: number; samples: number; max: number };

const gauge = (samples: readonly (Samples | undefined)[]): typeof Gauge.Type => ({
  mean: samples.map((bin) => (bin === undefined ? null : bin.sum / bin.samples)),
  max: samples.map((bin) => bin?.max ?? null),
});

// organismd says how many samples no mean is of, so a bin's mean is that of
// its points' means.
const instancesOf = (answer: Answer, window: Window) => {
  type Held = {
    id: string;
    version: string;
    ceilingMb: number | null;
    last: number;
    cpu: (Samples | undefined)[];
    memory: (Samples | undefined)[];
  };
  const held = new Map<string, Held>();
  const add = (
    bins: (Samples | undefined)[],
    bin: number,
    value: { mean: number; max: number },
  ) => {
    const before = bins[bin] ?? { sum: 0, samples: 0, max: 0 };
    bins[bin] = {
      sum: before.sum + value.mean,
      samples: before.samples + 1,
      max: Math.max(before.max, value.max),
    };
  };
  // organismd lists Instances by generation, so the newest are the last.
  for (const entry of (answer.instances ?? []).slice(-INSTANCE_ENTRIES_READ)) {
    const { instance: id, version } = entry;
    if (id.length > NAME_KEPT || version.length > NAME_KEPT) continue;
    for (const point of entry.points.slice(-POINTS_READ)) {
      const bin = binOf(window, point.t);
      if (bin === undefined || (!point.cpu && !point.memory)) continue;
      // An id can come back, as a failed candidate's generation used again
      // or a restart under another Ceiling, which is another Instance.
      const ceilingMb = entry.ceilingMb ?? null;
      const key = JSON.stringify([id, version, ceilingMb]);
      let instance = held.get(key);
      if (instance === undefined) {
        instance = {
          id,
          version,
          ceilingMb,
          last: point.t,
          cpu: Array.from({ length: window.bins }),
          memory: Array.from({ length: window.bins }),
        };
        held.set(key, instance);
      }
      instance.last = Math.max(instance.last, point.t);
      if (point.cpu) add(instance.cpu, bin, point.cpu);
      if (point.memory) add(instance.memory, bin, point.memory);
    }
  }
  const instances: MetricsInstance[] = [...held.values()]
    .sort((a, b) => b.last - a.last)
    .slice(0, INSTANCES_KEPT)
    .sort((a, b) => a.id.localeCompare(b.id, "en", { numeric: true }) || a.last - b.last)
    .map(({ id, version, ceilingMb, last, cpu, memory }) => ({
      id,
      version,
      ceilingMb,
      last,
      cpu: gauge(cpu),
      memory: gauge(memory),
    }));
  return { instances, instanceCount: held.size };
};

// Whether the answer counted or measured something in the bin before
// `window`: organismd's hours start `range` before now, which is not always
// where a bin of several hours does.
const heldBefore = (answer: Answer, { start, step }: Window) => {
  const before = (t: number) => t >= start - step && t < start;
  return (
    answer.series.some(
      ({ worker, points }) =>
        worker !== ROUTER && points.some(({ t, count }) => (count ?? 0) > 0 && before(t)),
    ) || (answer.instances ?? []).some(({ points }) => points.some(({ t }) => before(t)))
  );
};

const errorName = (type: string) =>
  NAMED_ERRORS.has(type) || (type.length <= CLASS_NAME_KEPT && CLASS_NAME.test(type))
    ? type
    : OTHER;

// The answer's types under the names viewers may see, most first. Past
// ERROR_TYPES_KEPT, the least counted join `other`.
const errorTypesOf = ({ errors }: Answer): MetricsFigures["errorTypes"] => {
  if (errors === undefined) return null;
  const counts = new Map<string, number>();
  const add = (name: string, count: number) => counts.set(name, (counts.get(name) ?? 0) + count);
  for (const { type, count } of errors.types) {
    if (count > 0) add(errorName(type), count);
  }
  const mostFirst = ([a, x]: [string, number], [b, y]: [string, number]) =>
    y - x || a.localeCompare(b);
  const named = [...counts].filter(([name]) => name !== OTHER).sort(mostFirst);
  for (const [name, count] of named.slice(ERROR_TYPES_KEPT)) {
    counts.delete(name);
    add(OTHER, count);
  }
  return [...counts].sort(mostFirst).map(([name, count]) => ({ name, count }));
};

/**
 * Decodes organismd's answer for `app` over `range` and merges it into the
 * range's bins, dropping every field viewers don't see.
 */
export const readMetrics = (app: string, range: MetricsRange, raw: unknown) =>
  Effect.gen(function* () {
    const answer = yield* Schema.decodeUnknownEffect(Answer)(raw);
    if (answer.app !== app || answer.range !== range) {
      return yield* Effect.fail(new Error("Other figures than asked for"));
    }
    const { step, bins } = BINS[range];
    const newest = Math.floor(Math.max(answer.end - 1, 0) / step) * step;
    let window = { start: Math.max(newest - (bins - 1) * step, 0), step, bins };
    // Held in a bin of its own, so that the bins add up to the answer.
    if (range !== "24h" && heldBefore(answer, window)) {
      window = { start: window.start - step, step, bins: bins + 1 };
    }
    const reading: MetricsReading = {
      ...window,
      recording: answer.recording,
      partial: answer.end < newest + step ? window.bins - 1 : null,
      since: answer.since ?? null,
      complete: answer.complete ?? true,
      leftOut: answer.leftOut ?? false,
      unrecorded: answer.unrecorded ?? false,
      dropped: { batches: answer.dropped.batches, exporter: answer.dropped.exporter },
      series: seriesOf(answer, window),
      ...instancesOf(answer, window),
      errorTypes: errorTypesOf(answer),
    };
    return reading;
  });

// The Versions drawn by name: the most used, ties by name.
const namedVersions = (series: readonly Series[]) => {
  const used = new Map<string, number>();
  for (const { version, cells } of series) {
    if (version === OTHER) continue;
    const count = cells.reduce((sum, cell) => sum + (cell?.count ?? 0), 0);
    used.set(version, (used.get(version) ?? 0) + count);
  }
  return [...used]
    .sort(([a, x], [b, y]) => y - x || a.localeCompare(b))
    .slice(0, VERSIONS_NAMED)
    .map(([version]) => version);
};

/**
 * The figures of `worker`, or of all Workers with `null`, as viewers see
 * them.
 */
export const publicMetrics = (reading: MetricsReading, worker: string | null): MetricsFigures => {
  const { series, ...rest } = reading;
  const selected = series.filter((entry) => worker === null || entry.worker === worker);
  const named = namedVersions(selected);
  const merged: (Cell | undefined)[] = Array.from({ length: reading.bins });
  const byVersion = new Map<string, number[]>();
  const total = emptyCell();
  for (const { version, cells } of selected) {
    const name = named.includes(version) ? version : OTHER;
    let counts = byVersion.get(name);
    if (counts === undefined) {
      counts = Array.from({ length: reading.bins }, () => 0);
      byVersion.set(name, counts);
    }
    cells.forEach((cell, bin) => {
      if (cell === undefined) return;
      addCell((merged[bin] ??= emptyCell()), cell);
      addCell(total, cell);
      counts[bin]! += cell.count;
    });
  }
  // The first bin that was idle, not unknown, if it has no count: any that
  // organismd kept figures in, unless it says some may be missing. It does not
  // keep when recording was off earlier in the range.
  const { since, start, step, bins, recording, complete, unrecorded } = reading;
  const idleFrom =
    since === null || !recording || !complete || unrecorded
      ? bins
      : Math.max(Math.floor((since - start) / step), 0);
  const perBin = (
    of: (cell: Cell, bin: number) => number | null,
    idle: number | null = null,
  ): Bins =>
    merged.map((cell, bin) =>
      cell === undefined ? (bin >= idleFrom ? idle : null) : of(cell, bin),
    );
  const counted = <Name extends string>(names: readonly Name[], of: (cell: Cell) => number[]) =>
    names.flatMap((name, index) =>
      (of(total)[index] ?? 0) === 0 ? [] : [{ name, count: perBin((cell) => of(cell)[index]!, 0) }],
    );
  const empty = total.count === 0 && idleFrom >= bins;
  return {
    ...rest,
    total: {
      count: empty ? null : total.count,
      errors: empty ? null : total.errors,
      ...percentiles(total),
    },
    count: perBin((cell) => cell.count, 0),
    errors: perBin((cell) => cell.errors, 0),
    p50: perBin((cell) => percentile(cell, 50)),
    p90: perBin((cell) => percentile(cell, 90)),
    p99: perBin((cell) => percentile(cell, 99)),
    versions: [...named, OTHER].flatMap((name) => {
      const counts = byVersion.get(name);
      return counts === undefined ? [] : [{ name, count: perBin((_, bin) => counts[bin]!, 0) }];
    }),
    triggers: counted(TRIGGERS, (cell) => cell.triggers),
    statuses: counted(STATUSES, (cell) => cell.statuses),
  };
};
