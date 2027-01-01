import { expect, test } from "bun:test";
import * as Effect from "effect/Effect";
import * as Schema from "effect/Schema";
import { fixtureMetrics } from "./fixture.ts";
import {
  BINS,
  ERROR_TYPES_KEPT,
  INSTANCES_KEPT,
  MetricsFigures,
  NO_RANGE,
  rangeOf,
  publicMetrics,
  readMetrics,
  type MetricsRange,
} from "./metrics.ts";

const MINUTE = 60_000;
const STEP = 10 * MINUTE;
// Three minutes into a bin.
const END = 1_798_800_000_000 + 3 * MINUTE;
// Where the newest bin of the last 24 hours starts.
const NEWEST = END - 3 * MINUTE;

const point = (t: number, count: number, extra: Record<string, unknown> = {}) => ({
  t,
  count,
  triggers: { http: count },
  statuses: { "2xx": count },
  duration: { zero: 0, buckets: [[80, count]] },
  ...extra,
});

const series = (worker: string, version: string, points: readonly unknown[]) => ({
  worker,
  version,
  points,
});

const answer = (extra: Record<string, unknown> = {}) => ({
  app: "shop",
  range: "24h",
  stepSeconds: 60,
  start: END - 24 * 60 * MINUTE,
  end: END,
  recording: true,
  histogram: { scale: 3, unit: "us" },
  dropped: { batches: 0, exporter: false },
  series: [],
  instances: [],
  ...extra,
});

const read = (raw: unknown, worker: string | null = null, range: MetricsRange = "24h") =>
  Effect.runSync(
    readMetrics("shop", range, raw).pipe(
      Effect.map((reading) => publicMetrics(reading, worker)),
      // What a viewer receives must satisfy the browser's schema.
      Effect.tap((figures) => Schema.encodeEffect(MetricsFigures)(figures)),
    ),
  );

test("minutes and series merge into UTC bins, the newest partial and the rest null", () => {
  const figures = read(
    answer({
      series: [
        series("shop", "v1", [
          point(NEWEST - STEP, 2, { errors: 1 }),
          point(NEWEST - STEP + 9 * MINUTE, 3),
          point(NEWEST, 4),
        ]),
        series("api", "v1", [point(NEWEST - STEP + MINUTE, 5)]),
      ],
    }),
  );
  expect(figures.bins).toBe(144);
  expect(figures.step).toBe(STEP);
  expect(figures.start).toBe(NEWEST - 143 * STEP);
  expect(figures.start % STEP).toBe(0);
  expect(figures.partial).toBe(143);
  expect(figures.since).toBeNull();
  expect(figures.count.slice(-3)).toEqual([null, 10, 4]);
  expect(figures.errors.slice(-3)).toEqual([null, 1, 0]);
  expect(figures.p50.slice(-3)).toEqual([null, expect.any(Number), expect.any(Number)]);
  expect(figures.total).toMatchObject({ count: 14, errors: 1 });
  expect(figures.count.filter((count) => count !== null)).toHaveLength(2);
});

test("a time on a bin's edge leaves no partial bin", () => {
  const figures = read(
    answer({ end: NEWEST, series: [series("shop", "v1", [point(NEWEST - 1, 1)])] }),
  );
  expect(figures.partial).toBeNull();
  expect(figures.count.at(-1)).toBe(1);
});

test("nothing counted is null everywhere, never zero", () => {
  const figures = read(answer({ recording: false }));
  expect(figures.recording).toBe(false);
  expect(figures.total).toEqual({ count: null, errors: null, p50: null, p90: null, p99: null });
  for (const bins of [figures.count, figures.errors, figures.p50, figures.p90, figures.p99]) {
    expect(new Set(bins)).toEqual(new Set([null]));
  }
  expect([figures.versions, figures.triggers, figures.statuses, figures.instances]).toEqual([
    [],
    [],
    [],
    [],
  ]);
});

test("percentiles come from merged histograms, not from averages", () => {
  const figures = read(
    answer({
      series: [
        series("shop", "v1", [
          { t: NEWEST, count: 99, duration: { zero: 0, buckets: [[57, 99]] } },
        ]),
        series("shop", "v2", [
          { t: NEWEST + MINUTE, count: 1, duration: { zero: 0, buckets: [[137, 1]] } },
        ]),
      ],
    }),
  );
  // The middle of bucket i, 2^((i + 0.5) / 8) microseconds, as organismd gives it.
  const middle = (index: number) => Math.round(2 ** ((index + 0.5) / 8));
  expect(figures.p50.at(-1)).toBe(middle(57));
  expect(figures.p99.at(-1)).toBe(middle(57));
  expect(figures.total.p99).toBe(middle(57));
  const zeros = read(
    answer({
      series: [
        series("shop", "v1", [
          { t: NEWEST, count: 10, duration: { zero: 9, buckets: [[137, 1]] } },
        ]),
      ],
    }),
  );
  expect([zeros.total.p50, zeros.total.p99]).toEqual([0, middle(137)]);
});

test("one Worker's figures leave the others out, and the router never counts", () => {
  const raw = answer({
    series: [
      series("shop", "v1", [point(NEWEST - STEP, 2)]),
      series("api", "v2", [point(NEWEST, 5, { triggers: { service: 5 } })]),
      series("organism-router", "v1", [point(NEWEST, 100)]),
    ],
  });
  expect(read(raw).total.count).toBe(7);
  const api = read(raw, "api");
  expect(api.total.count).toBe(5);
  expect(api.count.slice(-2)).toEqual([null, 5]);
  expect(api.versions.map(({ name }) => name)).toEqual(["v2"]);
  expect(api.triggers.map(({ name }) => name)).toEqual(["service"]);
  expect(read(raw, "organism-router").total.count).toBeNull();
});

test("the four most used Versions are named and the rest are other", () => {
  const counts = { a: 1, b: 60, c: 50, d: 40, e: 30, f: 2, other: 500 };
  const figures = read(
    answer({
      series: Object.entries(counts).map(([version, count]) =>
        series("shop", version, [point(NEWEST, count)]),
      ),
    }),
  );
  expect(figures.versions.map(({ name, count }) => [name, count.at(-1)])).toEqual([
    ["b", 60],
    ["c", 50],
    ["d", 40],
    ["e", 30],
    ["other", 503],
  ]);
  expect(figures.total.count).toBe(683);
});

test("only the triggers and status classes seen are listed, in order", () => {
  const figures = read(
    answer({
      series: [
        series("shop", "v1", [
          point(NEWEST, 3, {
            triggers: { cron: 1, http: 2, "private-trigger": 4 },
            statuses: { none: 1, "5xx": 2, private: 4 },
          }),
        ]),
      ],
    }),
  );
  expect(figures.triggers.map(({ name }) => name)).toEqual(["http", "cron"]);
  expect(figures.statuses.map(({ name }) => name)).toEqual(["5xx", "none"]);
  expect(JSON.stringify(figures)).not.toContain("private");
});

test("Instances are binned whichever Worker is asked for, without made-up figures", () => {
  const raw = answer({
    instances: [
      {
        instance: "shop.3",
        version: "v1",
        ceilingMb: 256,
        secret: "private-value",
        points: [
          { t: NEWEST, cpu: { mean: 2, max: 3 }, memory: { mean: 100, max: 110 } },
          { t: NEWEST + MINUTE, cpu: { mean: 4, max: 9 } },
          { t: NEWEST - STEP, memory: { mean: 90, max: 95 } },
        ],
      },
      { instance: "shop.4", version: "v2", points: [] },
    ],
  });
  const [instance, ...rest] = read(raw, "shop").instances;
  expect(rest).toEqual([]);
  expect(instance).toMatchObject({ id: "shop.3", version: "v1", ceilingMb: 256 });
  expect(instance?.cpu.mean.slice(-2)).toEqual([null, 3]);
  expect(instance?.cpu.max.slice(-2)).toEqual([null, 9]);
  expect(instance?.memory.mean.slice(-2)).toEqual([90, 100]);
  expect(JSON.stringify(read(raw))).not.toContain("private");
});

test("hostile names and counts of entries are bounded", () => {
  const long = "x".repeat(10_000);
  const figures = read(
    answer({
      series: [
        series(long, "v1", [point(NEWEST, 1)]),
        series("shop", long, [point(NEWEST, 1)]),
        ...Array.from({ length: 3_000 }, (_, n) => series(`w${n}`, `v${n}`, [point(NEWEST, 1)])),
        series("shop", "v1", [
          point(0, 1),
          point(END + 24 * 60 * MINUTE, 1),
          { t: NEWEST, count: 1, duration: { buckets: [[1_000_000, 1]] } },
        ]),
      ],
      instances: Array.from({ length: 200 }, (_, n) => ({
        instance: n === 0 ? long : `shop.${n}`,
        version: "v1",
        points: [{ t: NEWEST - n * MINUTE, cpu: { mean: 1, max: 1 } }],
      })),
    }),
  );
  // Every Worker still counts towards all of them.
  expect(figures.total.count).toBe(3_003);
  expect(figures.versions).toHaveLength(5);
  expect(figures.instances).toHaveLength(INSTANCES_KEPT);
  expect(JSON.stringify(figures)).not.toContain(long);
});

test("another App's answer, another range or a broken one is refused", () => {
  for (const raw of [
    answer({ app: "another" }),
    answer({ range: "7d" }),
    answer({ histogram: { scale: 4, unit: "us" } }),
    answer({ series: [series("shop", "v1", [point(NEWEST, -1)])] }),
    answer({ series: [series("shop", "v1", [point(NEWEST, 1.5)])] }),
    "<html>",
    null,
  ]) {
    expect(() => read(raw)).toThrow();
  }
});

test("past the entries read, the newest Instances are kept", () => {
  const instances = Array.from({ length: 1_100 }, (_, n) => ({
    instance: `shop.${n}`,
    version: "v1",
    points: [{ t: NEWEST - STEP + n, cpu: { mean: 1, max: 1 } }],
  }));
  const figures = read(answer({ instances }));
  expect(figures.instances.at(-1)?.id).toBe("shop.1099");
  expect(figures.instances.at(-1)?.last).toBe(NEWEST - STEP + 1_099);
});

test("each range has its bins", () => {
  for (const range of ["7d", "30d"] as const) {
    const figures = read(answer({ range }), null, range);
    expect([figures.step, figures.count.length]).toEqual([BINS[range].step, BINS[range].bins]);
    expect(figures.start % figures.step).toBe(0);
  }
});

// Every request of an answer's points, but the router's.
const requests = (raw: unknown) =>
  (raw as { series: { worker: string; points: { count: number }[] }[] }).series
    .filter(({ worker }) => worker !== "organism-router")
    .flatMap(({ points }) => points)
    .reduce((sum, { count }) => sum + count, 0);

test("over 7 and 30 days the bins add up to the answer, whatever the hour", () => {
  // Every hour of a day, so each offset of the 4 hour bins.
  for (let hour = 0; hour < 24; hour++) {
    const now = Date.UTC(2026, 11, 31, hour, 17);
    for (const range of ["7d", "30d"] as const) {
      const raw = fixtureMetrics("sample", range, now);
      const figures = Effect.runSync(
        readMetrics("sample", range, raw).pipe(
          Effect.map((reading) => publicMetrics(reading, null)),
          Effect.tap((held) => Schema.encodeEffect(MetricsFigures)(held)),
        ),
      );
      const binned = figures.count.reduce<number>((sum, count) => sum + (count ?? 0), 0);
      expect(binned).toBe(requests(raw));
      expect(figures.total.count).toBe(binned);
      // One bin more than the range's where it reaches into the one before.
      expect(figures.bins - BINS[range].bins).toBe(range === "30d" && hour % 4 !== 3 ? 1 : 0);
      expect(figures.partial).toBe(figures.bins - 1);
    }
  }
});

test("an address's range is 24 hours unless it names another", () => {
  expect([undefined, "", "1y", "7D", "24h", "7d", "30d"].map(rangeOf)).toEqual([
    "24h",
    "24h",
    "24h",
    "24h",
    "24h",
    "7d",
    "30d",
  ]);
});

test("each fixture App stands for its state", () => {
  const now = Date.now();
  const figures = (app: string, worker: string | null = null) =>
    Effect.runSync(
      readMetrics(app, "24h", fixtureMetrics(app, "24h", now)).pipe(
        Effect.map((reading) => publicMetrics(reading, worker)),
      ),
    );
  const sample = figures("sample");
  expect(sample.versions.map(({ name }) => name).at(-1)).toBe("other");
  expect(sample.triggers.map(({ name }) => name)).toEqual(["http", "service", "queue", "cron"]);
  expect(sample.total.errors).toBeGreaterThan(0);
  expect(figures("docs-6b1f").instances).toHaveLength(2);
  expect(figures("console-a41f").total.count).toBe(0);
  const young = figures("shop-1c2d");
  expect(young.since).toBe(now - 60 * MINUTE);
  expect(young.count[0]).toBeNull();
  const stopped = figures("blog-91be");
  expect(stopped.recording).toBe(false);
  expect(stopped.total.count).toBeGreaterThan(0);
  expect(stopped.count.at(-1)).toBeNull();
  expect(figures("blog-91be").instances.length).toBeGreaterThan(0);
  expect(figures("shop-8f3a").dropped).toEqual({ batches: 17, exporter: true });
  expect(figures("jobs-2d9c").instances).toEqual([]);
  expect(fixtureMetrics("legacy-3310", "24h", now)).toBeUndefined();
  expect(fixtureMetrics("store-4b7e", "7d", now)).toBe(NO_RANGE);
  expect(fixtureMetrics("store-4b7e", "24h", now)).not.toBe(NO_RANGE);
  expect(() => figures("metrics-55d0")).toThrow();
});

test("past the limits, the names kept are those counted last", () => {
  const retired = Array.from({ length: 20_000 }, (_, n) =>
    series(`a${n}`, "v1", [point(NEWEST - STEP, 1)]),
  );
  const raw = answer({ series: [...retired, series("live", "v2", [point(NEWEST, 7)])] });
  expect(read(raw).total.count).toBe(20_007);
  expect(read(raw, "live").total.count).toBe(7);
});

test("counts past a u32, whose sums a browser couldn't take, are refused", () => {
  const raw = answer({ series: [series("shop", "v1", [point(NEWEST, 2 ** 32)])] });
  expect(() => read(raw)).toThrow();
});

test("a bucket past a day is dropped, so no percentile is one a browser refuses", () => {
  const duration = (index: number) =>
    read(
      answer({
        series: [
          series("shop", "v1", [{ t: NEWEST, count: 1, duration: { buckets: [[index, 1]] } }]),
        ],
      }),
    ).total.p99;
  // `read` checks the figures against the browser's schema.
  expect(duration(290)).toBeGreaterThan(8e10);
  for (const index of [291, 424, 511]) expect(duration(index)).toBeNull();
});

test("an id that comes back under another Version or Ceiling is another Instance", () => {
  const entry = (version: string, ceilingMb: number, memory: number) => ({
    instance: "shop.3",
    version,
    ceilingMb,
    points: [{ t: NEWEST, cpu: { mean: 1, max: 1 }, memory: { mean: memory, max: memory } }],
  });
  const { instances } = read(
    answer({
      instances: [entry("v1", 256, 10), entry("v1", 512, 30), entry("v2", 512, 50)],
    }),
  );
  expect(
    instances.map(({ id, version, ceilingMb, memory }) => [
      id,
      version,
      ceilingMb,
      memory.mean.at(-1),
    ]),
  ).toEqual([
    ["shop.3", "v1", 256, 10],
    ["shop.3", "v1", 512, 30],
    ["shop.3", "v2", 512, 50],
  ]);
});

const typed = (types: readonly unknown[], extra: Record<string, unknown> = {}) =>
  answer({ errors: { types, ...extra } });

const named = (type: string, count = 1) => ({ type, count });

test("error types are the App's, most first, whichever Worker is asked for", () => {
  const raw = typed([named("HTTP 5xx", 3), named("TypeError", 12), named("exceededCpu", 5)]);
  const expected = [
    { name: "TypeError", count: 12 },
    { name: "exceededCpu", count: 5 },
    { name: "HTTP 5xx", count: 3 },
  ];
  expect(read(raw).errorTypes).toEqual(expected);
  expect(read(raw, "shop").errorTypes).toEqual(expected);
});

test("a type that isn't an error's name is other", () => {
  const kept = ["Error", "AbortError", "DOMException", "PaymentDeclinedError", "canceled", "other"];
  for (const type of kept)
    expect(read(typed([named(type)])).errorTypes).toEqual([{ name: type, count: 1 }]);
  const refused = [
    "paymentError",
    "Card4242Error",
    "Token sk-live Error",
    "user@example.com",
    "ok",
    "HTTP 4xx",
    "Failure",
    "",
    `${"A".repeat(36)}Error`,
  ];
  expect(read(typed(refused.map((type) => named(type)))).errorTypes).toEqual([
    { name: "other", count: refused.length },
  ]);
  expect(read(typed([named(`${"A".repeat(35)}Error`)])).errorTypes![0]!.name).not.toBe("other");
});

test("past the types kept, the least counted join other, and none of them are lost", () => {
  const letters = "ABCDEFGHIJKLMNOPQRSTUVWXY";
  const types = [...letters].map((letter, i) => named(`${letter}Error`, 100 - i));
  const held = read(typed([...types, named("other", 2), named("TypeError", 0)])).errorTypes!;
  expect(held).toHaveLength(ERROR_TYPES_KEPT + 1);
  const other = types.slice(ERROR_TYPES_KEPT).reduce((sum, { count }) => sum + count, 2);
  expect(held.find(({ name }) => name === "other")!.count).toBe(other);
  expect(held.map(({ count }) => count)).toEqual(
    held.map(({ count }) => count).toSorted((a, b) => b - a),
  );
  expect(held.some(({ name }) => name === "TypeError")).toBe(false);
});

test("an organismd without error types is told apart from one with no errors", () => {
  expect(read(answer()).errorTypes).toBeNull();
  expect(read(typed([])).errorTypes).toEqual([]);
});

test("errors summed over a range may pass what one of organismd's counts holds", () => {
  expect(read(typed([named("TypeError", 2 ** 33)])).errorTypes![0]!.count).toBe(2 ** 33);
});

test("time organismd kept figures in, with none counted, is zero, and only before it null", () => {
  const figures = (extra: Record<string, unknown> = {}) =>
    read(
      answer({
        since: NEWEST - 2 * STEP,
        series: [series("shop", "v1", [point(NEWEST, 4)])],
        ...extra,
      }),
    );
  const idle = figures();
  expect(idle.count.slice(-4)).toEqual([null, 0, 0, 4]);
  expect(idle.errors.slice(-4)).toEqual([null, 0, 0, 0]);
  expect(idle.versions[0]!.count.slice(-4)).toEqual([null, 0, 0, 4]);
  expect(idle.triggers[0]!.count.slice(-4)).toEqual([null, 0, 0, 4]);
  expect(idle.p50.slice(-4)).toEqual([null, null, null, expect.any(Number)]);

  // A quiet App counted nothing, which is a figure.
  const quiet = figures({ series: [] });
  expect(quiet.total).toMatchObject({ count: 0, errors: 0, p50: null });
  expect(quiet.count.slice(-4)).toEqual([null, 0, 0, 0]);

  // Where figures may be missing, no count says nothing.
  for (const extra of [{ recording: false }, { complete: false }, { unrecorded: true }]) {
    expect(figures(extra).count.slice(-4)).toEqual([null, null, null, 4]);
    expect(figures({ ...extra, series: [] }).total.count).toBeNull();
  }
  expect(figures({ complete: false }).complete).toBe(false);
  expect(figures({ unrecorded: true }).unrecorded).toBe(true);
  expect(idle).toMatchObject({ complete: true, unrecorded: false });
});

test("a count that isn't one fails the read", () => {
  for (const count of [-1, 1.5, 2 ** 53, "3", null]) {
    expect(() => read(typed([{ type: "TypeError", count }]))).toThrow();
  }
});

test("messages never reach the figures", () => {
  const raw = typed([named("TypeError")], {
    messages: [{ type: "TypeError", message: "secret-message", count: 1 }],
  });
  const reading = Effect.runSync(readMetrics("shop", "24h", raw));
  expect(JSON.stringify(reading)).not.toContain("secret-");
  expect(JSON.stringify(read(raw))).not.toContain("secret-");
});
