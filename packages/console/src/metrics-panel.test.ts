import { expect, test } from "bun:test";
import * as Effect from "effect/Effect";
import type { MetricsState } from "./data.ts";
import { fixtureDeploys, fixtureMetrics } from "./fixture.ts";
import { publicDeploys } from "./deploys.ts";
import { CardView, chartsOf, MetricsView, totalsOf } from "./metrics-panel.ts";
import { type MetricsFigures, type MetricsRange, publicMetrics, readMetrics } from "./metrics.ts";
import { formatTime } from "./chart-geometry.ts";
import { renderView } from "./render.test-util.ts";

const now = Date.UTC(2026, 11, 31, 20, 5);

const figures = (app: string, overrides: Partial<MetricsFigures> = {}): MetricsFigures => ({
  ...publicMetrics(Effect.runSync(readMetrics(app, "24h", fixtureMetrics(app, "24h", now))), null),
  ...overrides,
});

const ready = (app: string, overrides?: Partial<MetricsFigures>): MetricsState => ({
  state: "ready",
  metrics: figures(app, overrides),
  readAt: now,
  stale: false,
});

const none = (state: "unsupported" | "oversized" | "failed"): MetricsState => ({
  state,
  metrics: null,
  readAt: null,
  stale: false,
});

const text = (markup: string) =>
  markup
    .replace(/<[^>]+>/g, " ")
    .replace(/&#x27;|&#39;/g, "'")
    .replace(/\s+/g, " ")
    .trim();

const regions = (markup: string) =>
  [...markup.matchAll(/<(?:section|dl)\b[^>]*aria-label="([^"]*)"/g)].map(([, label]) => label);

const page = (metrics: MetricsState | null, recordRequests: boolean | null = true) =>
  renderView((h) =>
    MetricsView(h, { app: "sample", metrics, recordRequests, filtered: false, instances: [] }),
  );

const card = (metrics: MetricsState | null, recordRequests: boolean | null = true) =>
  renderView((h) =>
    CardView(h, { metrics, recordRequests, worker: "api", href: "/apps/sample/metrics" }),
  );

const ERRORS = "Errors by type";

const REQUESTS = [
  "Invocations by Version",
  "Invocations by trigger",
  "Responses by status",
  "Errors",
  "Error rate",
  "Duration",
];

test("a busy App shows its totals and every chart", async () => {
  const markup = await page(ready("sample"));
  expect(regions(markup)).toEqual([
    "Totals, last 24 hours",
    ...REQUESTS,
    ERRORS,
    "Memory",
    "CPU, of one core",
  ]);
  const words = text(markup);
  for (const part of [
    "Invocations",
    "Error rate",
    "Duration, 99%",
    "How long the Worker ran, not how long a visitor waited.",
    "HTTP",
    "Service binding",
    "Queue",
    "Cron",
    "Other",
    "5xx",
    "Ceiling",
    "still filling",
  ]) {
    expect(words).toContain(part);
  }
  for (const part of ["Recording off", "Low counts", "Figures start at"]) {
    expect(words).not.toContain(part);
  }
});

test("loading, unsupported, oversized and failed each say so", async () => {
  for (const view of [page, card]) {
    expect(text(await view(null))).toContain("Loading metrics…");
    expect(text(await view(none("unsupported")))).toContain("This organismd doesn't keep metrics.");
    expect(text(await view(none("oversized")))).toContain("There is too much data to show");
    expect(text(await view(none("failed")))).toContain("Couldn't read metrics. Retrying.");
  }
});

test("an App that counted nothing says so, and CPU and memory still show", async () => {
  const markup = await page(ready("console-a41f"));
  expect(text(markup)).toContain("No requests counted in the last 24 hours.");
  expect(regions(markup)).toEqual([ERRORS, "Memory", "CPU, of one core"]);
  const small = text(await card(ready("console-a41f")));
  expect(small).toContain("No requests counted in the last 24 hours.");
  expect(small).not.toContain("Invocations");
  // Idle, not unknown; unknown is never shown as zero.
  expect(totalsOf(figures("console-a41f")).map(({ value }) => value)).toEqual([
    "0",
    "0",
    "—",
    "—",
    "—",
    "—",
  ]);
  const off = figures("console-a41f", {
    total: {
      ...figures("jobs-2d9c").total,
      count: null,
      errors: null,
      p50: null,
      p90: null,
      p99: null,
    },
  });
  expect(totalsOf(off).map(({ value }) => value)).toEqual(Array.from({ length: 6 }, () => "—"));
});

test("recording off says how to turn it on and keeps the figures from before", async () => {
  const markup = await page(ready("blog-91be"), false);
  expect(text(markup)).toContain("Recording off");
  expect(text(markup)).toContain("set recordRequests: true");
  expect(regions(markup)).toEqual([
    "Totals, last 24 hours",
    ...REQUESTS,
    ERRORS,
    "Memory",
    "CPU, of one core",
  ]);
  expect(text(await card(ready("blog-91be")))).toContain("Recording off");
  // The status says so before any figures arrive.
  expect(text(await page(null, false))).toContain("Recording off");
});

test("figures that begin within the range say since when", async () => {
  for (const view of [page, card]) {
    expect(text(await view(ready("shop-1c2d")))).toContain("Figures start at");
    expect(text(await view(ready("sample")))).not.toContain("Figures start at");
  }
});

test("dropped requests are said in a sentence, with how many batches", async () => {
  for (const view of [page, card]) {
    expect(text(await view(ready("shop-8f3a")))).toContain(
      "17 batches of requests weren't counted, and the runtime dropped some requests before sending them, so the counts can be low.",
    );
    const one = ready("sample", { dropped: { batches: 1, exporter: false } });
    expect(text(await view(one))).toContain(
      "1 batch of requests wasn't counted, so the counts can be low.",
    );
    const runtime = ready("sample", { dropped: { batches: 0, exporter: true } });
    expect(text(await view(runtime))).toContain(
      "The runtime dropped some requests before sending them, so the counts can be low.",
    );
  }
});

test("figures still loading or an Instance not recorded are said", async () => {
  for (const view of [page, card]) {
    expect(text(await view(ready("sample", { complete: false })))).toContain("Still loading");
    expect(text(await view(ready("sample", { unrecorded: true })))).toContain("Not recording");
    const left = text(await view(ready("sample", { complete: false, leftOut: true })));
    expect(left).toContain("Some stored figures could not be loaded.");
    expect(left).not.toContain("Still loading");
    const whole = text(await view(ready("sample")));
    expect(whole).not.toContain("Still loading");
    expect(whole).not.toContain("Not recording");
  }
});

test("no errors is said only of requests that were counted", async () => {
  const errorless = (overrides: Partial<MetricsFigures>) => {
    const { total } = figures("sample");
    return ready("sample", { total: { ...total, errors: 0 }, errorTypes: [], ...overrides });
  };
  expect(text(await page(errorless({})))).toContain("No errors in the last 24 hours.");
  const dropped = errorless({ dropped: { batches: 2, exporter: false } });
  expect(text(await page(dropped))).toContain(
    "No errors among the requests counted in the last 24 hours.",
  );
  const none = { count: null, errors: null, p50: null, p90: null, p99: null };
  const uncounted = text(await page(errorless({ total: none, recording: false })));
  expect(uncounted).not.toContain("No errors");
});

test("the percentiles, and Instances past the hues, differ by more than colour", () => {
  const duration = chartsOf(figures("sample"), []).requests.find(
    ({ label }) => label === "Duration",
  )!;
  expect(duration.series.map(({ stroke }) => stroke)).toEqual(["solid", "dashed", "dotted"]);
  const measured = figures("docs-6b1f");
  const many = Array.from({ length: 16 }, (_, i) => ({ ...measured.instances[0]!, id: `${i}` }));
  const [memory] = chartsOf({ ...measured, instances: many }, []).instances;
  const looks = memory!.series.map(({ color, stroke }) => `${color} ${stroke}`);
  expect(new Set(looks).size).toBe(16);
  expect(new Set(memory!.series.slice(0, 4).map(({ stroke }) => stroke)).size).toBe(4);
});

test("an App without CPU or memory figures says so", async () => {
  const markup = await page(ready("jobs-2d9c"));
  expect(text(markup)).toContain("No CPU or memory measured");
  expect(regions(markup)).not.toContain("Memory");
});

test("a Roll's two Instances are two lines, named as the status names them", () => {
  const measured = figures("docs-6b1f");
  const [memory] = chartsOf(measured, [{ id: measured.instances[0]!.id, name: "7" }]).instances;
  expect(memory!.series).toHaveLength(2);
  expect(memory!.series[0]!.name).toStartWith("Instance 7 · ");
  expect(memory!.series[1]!.name).toStartWith(measured.instances[1]!.id);
  expect(memory!.limits.map(({ label }) => label)).toContain("Ceiling");
});

test("the error rate has a gap where nothing was counted", () => {
  const rate = chartsOf(figures("shop-1c2d"), []).requests.find(
    ({ label }) => label === "Error rate",
  )!;
  expect(rate.series[0]!.values[0]).toBeNull();
});

test("the card shows invocations, duration and errors of its Worker and opens the page", async () => {
  const markup = await card(ready("sample"));
  expect(markup).toContain('aria-label="Open Metrics"');
  expect(markup).toContain('href="/apps/sample/metrics"');
  const words = text(markup);
  for (const part of ["Last 24 hours", "api", "Invocations", "Duration, median", "Errors"]) {
    expect(words).toContain(part);
  }
  expect(words).toContain("Run time, not visitor wait");
  expect([...markup.matchAll(/role="slider"/g)]).toHaveLength(3);
});

test("two entries of one Instance id are two lines told apart, each with its Ceiling", () => {
  const measured = figures("docs-6b1f");
  const first = measured.instances[0]!;
  const [memory] = chartsOf(
    { ...measured, instances: [first, { ...first, ceilingMb: 1_024 }] },
    [],
  ).instances;
  const names = memory!.series.map(({ name }) => name);
  expect(new Set(names).size).toBe(2);
  expect(names[1]).toEndWith("· 1 GiB");
  expect(memory!.limits.map(({ value }) => value)).toEqual([
    first.ceilingMb! * 1024 * 1024,
    1_024 * 1024 * 1024,
  ]);
});

test("figures a refresh failed to replace say so, with when they are from", async () => {
  for (const view of [page, card]) {
    const words = text(await view({ ...ready("sample"), stale: true }));
    expect(words).toContain(`Couldn't refresh. These figures are from ${formatTime(now)}.`);
    expect(words).toContain("Invocations");
    expect(text(await view(ready("sample")))).not.toContain("Couldn't refresh");
  }
});

const over = (app: string, range: MetricsRange): MetricsState => ({
  state: "ready",
  metrics: publicMetrics(
    Effect.runSync(readMetrics(app, range, fixtureMetrics(app, range, now))),
    null,
  ),
  readAt: now,
  stale: false,
});

const history = (app: string) => Effect.runSync(publicDeploys(app, fixtureDeploys(app, now)));

const long = (app: string, range: "7d" | "30d") =>
  renderView((h) =>
    MetricsView(h, {
      app,
      metrics: over(app, range),
      recordRequests: true,
      filtered: false,
      instances: [],
      range,
      deploys: { state: "ready", deploys: history(app) },
    }),
  );

test("a longer range says so, marks its deploys and names the four busiest Versions", async () => {
  const markup = await long("sample", "30d");
  expect(regions(markup)).toEqual([
    "Deploys in range",
    "Totals, last 30 days",
    ...REQUESTS,
    ERRORS,
    "Memory",
    "CPU, of one core",
  ]);
  const words = text(markup);
  expect(words).toContain("Median");
  expect(words).not.toContain("Half");
  expect(markup).toMatch(/\d+ deploys marked/);
  expect(markup).toMatch(/aria-label="\d+ deploys, /);
  const versions = chartsOf(over("sample", "30d").metrics!, []).requests[0]!;
  expect(versions.series.map(({ name }) => name)).toEqual([
    expect.any(String),
    expect.any(String),
    expect.any(String),
    expect.any(String),
    "Other",
  ]);
});

test("over a long range the four Instances measured last are drawn, and the rest counted", async () => {
  const figures = over("sample", "30d").metrics!;
  expect(figures.instanceCount).toBe(12);
  const [memory] = chartsOf(figures, []).instances;
  expect(memory!.series.map(({ name }) => name.split(" ")[0])).toEqual([
    "sample.8",
    "sample.9",
    "sample.10",
    "sample.11",
  ]);
  expect(text(await long("sample", "30d"))).toContain("8 more ran in this range.");
  // Over a day, Instances that ran together are all drawn.
  expect(chartsOf({ ...figures, step: 600_000 }, []).instances[0]!.series).toHaveLength(12);
});

test("past the Instances a frame holds, the caption counts those drawn", async () => {
  const measured = figures("docs-6b1f");
  const instances = Array.from({ length: 32 }, (_, i) => ({
    ...measured.instances[0]!,
    id: `a.${i}`,
  }));
  const words = text(await page(ready("docs-6b1f", { instances, instanceCount: 40 })));
  expect(words).toContain("Showing the 32 most recent Instances; 8 more ran in this range.");
});

test("the Instances drawn are those measured last, not those sharing its bin", () => {
  const measured = over("sample", "30d").metrics!;
  const [first, ...rest] = measured.instances;
  const instances = [{ ...first!, last: now + 1 }, ...rest];
  const [memory] = chartsOf({ ...measured, instances }, []).instances;
  expect(memory!.series[0]!.name).toStartWith(`${first!.id} `);
});

test("a history as long as organismd keeps says the range reaches further back", async () => {
  expect(text(await long("blog-91be", "30d"))).toContain("Only the last 50 deploys are kept.");
  expect(text(await long("sample", "30d"))).not.toContain("deploys are kept");
});

test("a young App says where its data begins, and that before it is not no traffic", async () => {
  const words = text(await long("docs-6b1f", "7d"));
  expect(words).toContain("Figures start at");
  expect(words).toContain("no data, not no traffic");
  expect(words).toContain("No data");
});

test("an organismd from before the range says so, and the range picker keeps 24 hours", async () => {
  const markup = await renderView((h) =>
    MetricsView(h, {
      app: "sample",
      metrics: { state: "no-range", metrics: null, readAt: null, stale: false },
      recordRequests: true,
      filtered: false,
      instances: [],
      range: "7d",
    }),
  );
  expect(text(markup)).toContain(
    "This organismd can't show 7 days of metrics. Upgrade it, or choose 24 hours.",
  );
});

const panelOf = (markup: string) =>
  /<section[^>]*aria-label="Errors by type"[\s\S]*?<\/section>/.exec(markup)![0];

const byType = async (metrics: MetricsState, filtered = false) =>
  panelOf(
    await renderView((h) =>
      MetricsView(h, { app: "sample", metrics, recordRequests: true, filtered, instances: [] }),
    ),
  );

test("errors are listed by type, most first, with counts and shares that add up", async () => {
  const held = figures("sample");
  expect(held.errorTypes!.reduce((sum, { count }) => sum + count, 0)).toBe(held.total.errors!);
  const markup = await byType(ready("sample"));
  const rows = [...markup.matchAll(/<li\b[\s\S]*?<\/li>/g)].map(([row]) => text(row));
  expect(rows.map((row) => row.split(/ [\d,]+ (?=[<\d])/)[0])).toEqual(
    held.errorTypes!.map(({ name }) => name),
  );
  const first = held.errorTypes![0]!;
  expect(rows[0]).toContain(`${first.name} ${first.count.toLocaleString("en-US")}`);
  expect(rows[0]).toMatch(/\d+(\.\d+)?%/);
  const words = text(markup);
  for (const part of [
    "The Worker answered with an error status, 500 to 599.",
    "more CPU time",
    "more memory",
    "names that don't look like an error type",
    "organismctl app errors sample",
  ]) {
    expect(words).toContain(part);
  }
  for (const part of ["fixture-private-message", "4242", "whole App", "can differ"]) {
    expect(markup).not.toContain(part);
  }
});

test("with one Worker picked, the types are said to be the whole App's", async () => {
  expect(text(await byType(ready("sample"), true))).toContain("These are the whole App's errors");
});

test("a sum that the hours leave unlike Errors says why", async () => {
  const errorTypes = [{ name: "TypeError", count: 1 }];
  expect(text(await byType(ready("sample", { errorTypes })))).toContain("can differ from Errors");
});

test("one type is all the errors", async () => {
  const words = text(await byType(ready("shop-8f3a")));
  expect(words).toContain("HTTP 5xx");
  expect(words).toContain("100%");
});

test("no errors, no types and an older organismd each say so", async () => {
  const none = text(await byType(ready("jobs-2d9c")));
  expect(none).toContain("No errors in the last 24 hours.");
  expect(none).not.toContain("organismctl");
  for (const range of ["7d", "30d"] as const) {
    expect(text(await byType(over("jobs-2d9c", range)))).toContain("No errors in the last");
  }
  // One Worker's none says nothing of the App's, and its errors are the App's.
  expect(text(await byType(ready("jobs-2d9c"), true))).toContain(
    "organismd has no error types for the last 24 hours.",
  );
  expect(text(await byType(ready("sample", { errorTypes: [] }), true))).toContain(
    "organismd has no types for these errors.",
  );
  expect(text(await byType(ready("shop-1c2d")))).toContain(
    "This organismd doesn't keep error types.",
  );
  expect(text(await byType(ready("sample", { errorTypes: [] })))).toContain(
    "organismd has no types for these errors.",
  );
});
