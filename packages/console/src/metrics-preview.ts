// The Metrics page and card drawn with made-up figures, shown only where
// `SHOWS_METRICS` (`src/features.ts`) is set. organismd keeps no history and
// counts no invocations yet: ORG-267 replaces the figures with real ones.
import type { Html } from "effect/ui/html";
import type { ConfigState } from "./data.ts";
import type { AppStatus } from "./status.ts";
import { Tag, type Tone } from "./ui/ui.ts";
import { WorkerPicker } from "./worker-picker.ts";

const POINTS = 40;

// A made-up history from 0 to 1 that ends at `end`.
const history = (seed: string, end: number, swing: number, length = POINTS): number[] => {
  let state = [...seed].reduce((n, c) => (n * 31 + c.charCodeAt(0)) >>> 0, 7);
  const random = () => (state = (state * 1_103_515_245 + 12_345) >>> 0) / 2 ** 32;
  const points = [end];
  while (points.length < length) {
    const next = points[0]! + (random() - 0.5) * swing + (end - points[0]!) * 0.2;
    points.unshift(Math.min(1, Math.max(0.004, next)));
  }
  return points;
};

const pct = (share: number) => `${(share * 100).toFixed(share < 0.1 ? 1 : 0)}%`;

const Line = <M>(
  h: Html.H<M>,
  o: {
    points: number[];
    height: string;
    limit?: boolean;
    format?: (n: number) => string;
    ago?: (steps: number) => string;
  },
) => {
  const at = (n: number, i: number) => `${(i / (POINTS - 1)) * 100},${(1 - n) * 96 + 2}`;
  const path = `M${o.points.map(at).join("L")}`;
  return h.div.class("relative w-full", o.height).children(
    h.svg
      .attrs({ viewBox: "0 0 100 100", preserveAspectRatio: "none", "aria-hidden": "true" })
      .class("absolute inset-0 size-full overflow-visible")
      .children(
        h.path.attrs({
          d: `${path}L100,100L0,100Z`,
          fill: "var(--color-violet)",
          "fill-opacity": "0.1",
        }),
        o.limit &&
          h.path.attrs({
            d: "M0,2H100",
            stroke: "var(--color-muted)",
            "stroke-width": "1.5",
            "stroke-dasharray": "6 4",
            "vector-effect": "non-scaling-stroke",
          }),
        h.path.attrs({
          d: path,
          fill: "none",
          stroke: "var(--color-violet)",
          "stroke-width": "2",
          "stroke-linejoin": "round",
          "vector-effect": "non-scaling-stroke",
        }),
      ),
    // Moving along the line reads out each point.
    h.div.class("absolute inset-0 flex").children(
      o.points.map((n, i) =>
        h.span
          .key(String(i))
          .class("group relative flex-1")
          .children(
            h.span.class(
              "pointer-events-none absolute inset-y-0 left-1/2 hidden border-l border-muted group-hover:block",
            ),
            h.span
              .class(
                "pointer-events-none absolute left-1/2 hidden size-2.5 -translate-x-1/2 -translate-y-1/2 rounded-full border-2 border-panel bg-violet group-hover:block",
              )
              .style({ top: `${(1 - n) * 96 + 2}%` }),
            h.span
              .class(
                "pointer-events-none absolute bottom-full z-10 mb-1 hidden flex-col rounded-[6px] border border-edge bg-canvas px-2.5 py-1.5 text-[12px] whitespace-nowrap group-hover:flex",
                i < POINTS / 2 ? "left-0" : "right-0",
              )
              .children(
                h.span.class("font-medium tabular-nums").children((o.format ?? pct)(n)),
                h.span
                  .class("text-muted")
                  .children((o.ago ?? ((steps: number) => `${steps * 5} s ago`))(POINTS - 1 - i)),
              ),
          ),
      ),
    ),
  );
};

const STEPS = 72;
const HOURS = 24;
// The made-up deploys: the steps they fall on, and the Versions they brought.
type Deploy = { step: number; version: string };
const deploysOf = (app: AppStatus): Deploy[] => [
  { step: 27, version: "3d8f02" },
  { step: 53, version: (app.version ?? "unknown").slice(0, 6) },
];

// Checked against the panel colour for colour-blind readers, in this order.
const HUES = ["#9875ff", "#c98a2b", "#3f9ad6", "#d6589f"];
// Percentiles are one measure, so one hue: the slowest is the strongest.
const RANKS = ["#5a4a94", "#7d63cc", "#b9a3ff"];

type Source = { tone: Tone; label: string };
const LIVE: Source = { tone: "green", label: "Measured today" };
const COLLECT: Source = { tone: "red", label: "Needs collection" };

type Series = { name: string; points: number[]; color: string; total: string };

const timeOf = (step: number) => {
  const minutes = Math.round((step / (STEPS - 1)) * HOURS * 60);
  return `${String(Math.floor(minutes / 60) % 24).padStart(2, "0")}:${String(minutes % 60).padStart(2, "0")}`;
};

const Chart = <M>(
  h: Html.H<M>,
  options: {
    label: string;
    deploys: Deploy[];
    max: number;
    unit: (value: number) => string;
    series: Series[];
    bars?: boolean;
    limit?: string;
  },
) => {
  const { label, deploys, max, unit, series, bars, limit } = options;
  const y = (value: number) => (1 - Math.min(value / max, 1)) * 100;
  const x = (step: number) => (step / (STEPS - 1)) * 100;
  return h.div.class("flex flex-col gap-3").children(
    h.ul.class("flex flex-wrap gap-x-5 gap-y-1 text-[12px]").children(
      series.map(({ name, color, total }) =>
        h.li
          .key(name)
          .class("flex items-center gap-2")
          .children(
            h.span
              .attr("aria-hidden", "true")
              .class("size-2 rounded-full")
              .style({ background: color }),
            h.span.class("text-muted").children(name),
            h.span.class("tabular-nums").children(total),
          ),
      ),
    ),
    h.div.class("grid grid-cols-[52px_minmax(0,1fr)] gap-x-3").children(
      h.div
        .class("flex h-40 flex-col justify-between text-right text-[11px] text-muted tabular-nums")
        .children(
          [1, 0.5, 0].map((share) =>
            h.span
              .key(String(share))
              .class("-my-2")
              .children(unit(max * share)),
          ),
        ),
      h.div
        .attrs({ role: "img", "aria-label": `${label}, last 24 hours` })
        .class("relative h-40")
        .children(
          [0, 50, 100].map((top) =>
            h.div
              .key(`grid-${top}`)
              .class("absolute inset-x-0 border-t border-hair")
              .style({ top: `${top}%` }),
          ),
          bars
            ? h.div
                .key("bars")
                .class("absolute inset-0 flex items-end gap-[2px]")
                .children(
                  series[0]!.points.map((value, step) =>
                    h.span
                      .key(String(step))
                      .class("flex-1 rounded-t-[3px]")
                      .style({ height: `${100 - y(value)}%`, background: series[0]!.color }),
                  ),
                )
            : h.svg
                .key("lines")
                .attrs({ viewBox: "0 0 100 100", preserveAspectRatio: "none" })
                .class("absolute inset-0 size-full overflow-visible")
                .children(
                  series.map(({ name, points, color }) =>
                    h.path.key(name).attrs({
                      d: `M${points.map((value, step) => `${x(step)},${y(value)}`).join("L")}`,
                      fill: "none",
                      stroke: color,
                      "stroke-width": "2",
                      "stroke-linejoin": "round",
                      "vector-effect": "non-scaling-stroke",
                    }),
                  ),
                ),
          limit !== undefined &&
            h.span
              .key("limit")
              .class(
                "absolute inset-x-0 top-0 border-t-[1.5px] border-dashed border-muted pt-1 text-right text-[11px] text-muted",
              )
              .children(limit),
          deploys.map(({ step, version }) =>
            h.span
              .key(version)
              .class("absolute inset-y-0 border-l border-edge pl-1 text-[10px] text-muted")
              .style({ left: `${x(step)}%` })
              .children(version),
          ),
          h.div
            .key("hover")
            .class("absolute inset-0 flex")
            .children(
              Array.from({ length: STEPS }, (_, step) =>
                h.span
                  .key(String(step))
                  .class("group relative flex-1 hover:bg-ink/10")
                  .children(
                    h.span
                      .class(
                        "pointer-events-none absolute top-2 z-10 hidden flex-col gap-1 rounded-[6px] border border-edge bg-canvas px-3 py-2 text-[12px] whitespace-nowrap group-hover:flex",
                        step < STEPS / 2 ? "left-full ml-2" : "right-full mr-2",
                      )
                      .children(
                        h.span.class("text-muted").children(timeOf(step)),
                        series.map(({ name, points, color }) =>
                          h.span
                            .key(name)
                            .class("flex items-center gap-2")
                            .children(
                              h.span.class("size-2 rounded-full").style({ background: color }),
                              h.span.children(name),
                              h.span
                                .class("ml-auto pl-3 tabular-nums")
                                .children(unit(points[step]!)),
                            ),
                        ),
                      ),
                  ),
              ),
            ),
        ),
      h.span,
      h.div
        .class("flex justify-between pt-2 text-[11px] text-muted tabular-nums")
        .children(
          [0, 0.25, 0.5, 0.75, 1].map((share) =>
            h.span.key(String(share)).children(share === 1 ? "now" : timeOf(share * (STEPS - 1))),
          ),
        ),
    ),
  );
};

/**
 * The Metrics page: what an App's Workers did in the last 24 hours.
 */
export const Metrics = <M>(
  h: Html.H<M>,
  options: {
    app: AppStatus;
    config: ConfigState;
    worker: string | undefined;
    onSelectWorker: (script: string | undefined) => M;
  },
) => {
  const { app, config, worker, onSelectWorker } = options;
  const workers =
    config._tag === "Ready"
      ? (config.data?.workers ?? []).filter((candidate) => candidate.role !== "router")
      : [];
  const seed = worker ?? app.name;
  const line = (name: string, end: number, swing: number, scale: number) =>
    history(`${seed}${name}`, end, swing, STEPS).map((share) => share * scale);
  const sum = (points: number[]) => Math.round(points.reduce((n, value) => n + value, 0));
  const count = (value: number) =>
    value >= 1_000 ? `${(value / 1_000).toFixed(1)}K` : String(Math.round(value));
  const ms = (value: number) => `${value < 10 ? value.toFixed(1) : Math.round(value)} ms`;
  const percent = (value: number) => `${value.toFixed(1)}%`;
  const series = (
    names: [string, number[]][],
    total: (points: number[]) => string,
    colors = HUES,
  ): Series[] =>
    names.map(([name, points], i) => ({ name, points, color: colors[i]!, total: total(points) }));
  const last = (format: (value: number) => string) => (points: number[]) => format(points.at(-1)!);

  const http = line("http", 0.55, 0.4, 1_400);
  const calls = line("calls", 0.25, 0.2, 1_400);
  const queue = line("queue", 0.08, 0.08, 1_400);
  const cron = line("cron", 0.02, 0.02, 1_400);
  const failed = line("failed", 0.08, 0.1, 30).map((n, step) => (step === 48 ? 24 : n * 0.5));
  const rejected = line("rejected", 0.1, 0.12, 300);
  const spread = (name: string, scale: number) => {
    const fast = line(`${name}50`, 0.12, 0.05, scale);
    const slow = fast.map((n, i) => n + line(`${name}90`, 0.14, 0.12, scale)[i]!);
    const slowest = slow.map((n, i) => n + line(`${name}99`, 0.3, 0.45, scale)[i]!);
    return series(
      [
        ["Half", fast],
        ["90%", slow],
        ["99%", slowest],
      ],
      last(ms),
      RANKS,
    );
  };
  const ceiling = app.instances[0]?.memoryMb ?? 512;
  const cgroup = app.instances[0]?.cgroup;
  const memoryNow = (cgroup?.memoryCurrentBytes ?? 0) / 1024 ** 2;
  const memory = line("memory", memoryNow / ceiling, 0.05, ceiling);
  const cpu = line("cpu", Math.min((cgroup?.cpuPercent ?? 0) / 100, 1), 0.1, 100);
  const every = http.map((n, step) => n + calls[step]! + queue[step]! + cron[step]!);
  const deploys = deploysOf(app);
  // Each Version serves from its deploy to the next, when a Roll moves traffic.
  const versions = ["a41c77", ...deploys.map((deploy) => deploy.version)].map(
    (version, i): [string, number[]] => {
      const from = deploys[i - 1]?.step ?? 0;
      const to = deploys[i]?.step ?? STEPS;
      return [version, every.map((n, step) => (step >= from && step < to ? n : 0))];
    },
  );
  const invocations = sum(http) + sum(calls) + sum(queue) + sum(cron);
  const duration = spread("duration", 800);

  const tile = (label: string, value: string, source: Source) =>
    h.div
      .key(label)
      .class("flex min-w-0 flex-col gap-1 bg-panel px-5 py-4")
      .children(
        h.span
          .class("flex items-center gap-2 text-[13px] text-muted")
          .children(
            h.span
              .attr("title", source.label)
              .class("size-[7px] shrink-0 rounded-full", source === LIVE ? "bg-live" : "bg-err"),
            label,
          ),
        h.span
          .class("text-[24px] leading-tight font-semibold tracking-[-0.045em] tabular-nums")
          .children(value),
      );
  const panel = (label: string, source: Source, chart: ReturnType<typeof Chart<M>>, wide = false) =>
    h.section
      .key(label)
      .attr("aria-label", label)
      .class(
        "flex min-w-0 flex-col gap-4 rounded-[12px] border border-hair bg-panel p-5",
        wide && "xl:col-span-2",
      )
      .children(
        h.div
          .class("flex items-center justify-between gap-3")
          .children(
            h.h3.class("text-[14px] font-medium").children(label),
            Tag(h, source.tone).children(source.label),
          ),
        chart,
      );
  const group = (label: string, panels: ReturnType<typeof panel>[]) =>
    h.div
      .key(label)
      .class("flex flex-col gap-3")
      .children(
        h.h2.class("text-[16px] font-semibold").children(label),
        h.div.class("grid grid-cols-1 gap-3 xl:grid-cols-2").children(panels),
      );

  return h.div.class("flex flex-col gap-6").children(
    h.div
      .key("summary")
      .class("overflow-hidden rounded-[12px] border border-hair")
      .children(
        WorkerPicker(h, { app: app.name, workers, worker, onSelect: onSelectWorker }),
        h.div
          .class("flex h-11 items-center gap-2 border-b border-hair bg-raised px-5 text-[14px]")
          .children(
            "Key metrics",
            Tag(h, "neutral").children("Last 24 hours"),
            h.span.class("ml-auto").children(Tag(h, "amber").children("Made-up data")),
          ),
        h.div
          .class("grid grid-cols-2 gap-px bg-hair lg:grid-cols-3 2xl:grid-cols-6")
          .children(
            tile("Invocations", count(invocations), COLLECT),
            tile("Error rate", percent((sum(failed) / invocations) * 100), COLLECT),
            tile("Duration, slowest 1%", duration[2]!.total, COLLECT),
            tile("Duration, half", duration[0]!.total, COLLECT),
            tile("Memory now", `${Math.round(memoryNow)} MiB`, LIVE),
            tile("CPU now", percent(cgroup?.cpuPercent ?? 0), LIVE),
          ),
      ),
    group("Traffic", [
      panel(
        "Invocations by version",
        COLLECT,
        Chart(h, {
          deploys,
          label: "Invocations by version",
          max: 2_400,
          unit: count,
          series: series(versions, (points) => count(sum(points))),
        }),
        true,
      ),
      panel(
        "Invocations by trigger",
        COLLECT,
        Chart(h, {
          deploys,
          label: "Invocations by trigger",
          max: 1_400,
          unit: count,
          series: series(
            [
              ["HTTP", http],
              ["Service binding", calls],
              ["Queue", queue],
              ["Cron", cron],
            ],
            (points) => count(sum(points)),
          ),
        }),
      ),
      panel(
        "Responses by status",
        COLLECT,
        Chart(h, {
          deploys,
          label: "Responses by status",
          max: 1_400,
          unit: count,
          series: [
            ["2xx", http, "#9875ff"] as const,
            ["4xx", rejected, "#c98a2b"] as const,
            ["5xx", failed, "#ff7d86"] as const,
          ].map(([name, points, color]) => ({ name, points, color, total: count(sum(points)) })),
        }),
      ),
    ]),
    group("Errors", [
      panel(
        "Errors",
        COLLECT,
        Chart(h, {
          deploys,
          label: "Errors",
          max: 30,
          unit: count,
          bars: true,
          series: [
            {
              name: "Uncaught exceptions",
              points: failed,
              color: "#ff7d86",
              total: count(sum(failed)),
            },
          ],
        }),
      ),
      h.section
        .key("top")
        .attr("aria-label", "Errors by type")
        .class("flex min-w-0 flex-col gap-4 rounded-[12px] border border-hair bg-panel p-5")
        .children(
          h.div
            .class("flex items-center justify-between gap-3")
            .children(
              h.h3.class("text-[14px] font-medium").children("Errors by type"),
              Tag(h, COLLECT.tone).children(COLLECT.label),
            ),
          h.ol.class("flex flex-col gap-1 text-[13px]").children(
            [
              ["Error", 41],
              ["TypeError", 17],
              ["D1_ERROR", 6],
            ].map(([message, times]) =>
              h.li
                .key(String(message))
                .class("relative flex h-9 items-center justify-between gap-3 px-3")
                .children(
                  h.span
                    .attr("aria-hidden", "true")
                    .class("absolute inset-y-0 left-0 rounded-[4px] bg-raised")
                    .style({ width: `${(Number(times) / 41) * 100}%` }),
                  h.span.class("relative truncate").children(String(message)),
                  h.span.class("relative tabular-nums").children(String(times)),
                ),
            ),
          ),
        ),
    ]),
    group("Latency", [
      panel(
        "Duration",
        COLLECT,
        Chart(h, { deploys, label: "Duration", max: 800, unit: ms, series: duration }),
        true,
      ),
    ]),
    group("Instance", [
      panel(
        "Memory",
        LIVE,
        Chart(h, {
          deploys,
          label: "Memory",
          max: ceiling,
          unit: (value) => `${Math.round(value)} MiB`,
          limit: "Limit",
          series: series(
            [["In use", memory]],
            last((n) => `${Math.round(n)} MiB`),
          ),
        }),
      ),
      panel(
        "CPU, of one core",
        LIVE,
        Chart(h, {
          deploys,
          label: "CPU",
          max: 100,
          unit: (value) => `${Math.round(value)}%`,
          series: series([["CPU", cpu]], last(percent)),
        }),
      ),
    ]),
    h.p
      .key("note")
      .class("text-[12px] text-muted")
      .children(
        "Memory and CPU cover the whole App, since its Workers share one Instance. They are measured today, but organismd keeps no history. The vertical lines are deploys, which need the version history.",
      ),
  );
};

/**
 * The last 24 hours of a Worker, or of every App when `href` is left out: a
 * card under a graph or the Apps, opening the Metrics page at `href`.
 */
export const MetricsStrip = <M>(h: Html.H<M>, worker: string, href?: string) => {
  const ago = (steps: number) => `${((steps * 24) / (POINTS - 1)).toFixed(1)} h ago`;
  const size = history(`${worker}size`, 0.5, 0.6)[0]!;
  const invocations = history(`${worker}invocations`, 0.6, 0.45);
  const cpuTime = history(`${worker}cpu`, 0.55, 0.2);
  const peak = 200 + size * 3_000;
  const count = Math.round(invocations.reduce((n, share) => n + share * peak, 0));
  const milliseconds = (share: number) => `${Math.round(share * 180)} ms`;
  const figure = (
    label: string,
    value: string,
    change: { text: string; bad: boolean } | undefined,
    chart: ReturnType<typeof Line<M>> | undefined,
  ) =>
    h.div
      .key(label)
      .class("flex min-w-0 flex-col gap-1 bg-panel pt-4")
      .children(
        h.span.class("px-5 text-[13px] text-muted").children(label),
        h.div
          .class("flex items-baseline gap-2 px-5")
          .children(
            h.span
              .class("text-[24px] leading-tight font-semibold tracking-[-0.045em] tabular-nums")
              .children(value),
            change &&
              h.span
                .class("text-[12px] tabular-nums", change.bad ? "text-err" : "text-muted")
                .children(change.text),
          ),
        chart ??
          h.div
            .class("grid h-12 place-items-center text-[12px] text-muted")
            .children("None in the last 24 hours"),
      );
  const card = "block shrink-0 overflow-hidden rounded-[12px] border border-hair bg-hair";
  return (
    href === undefined
      ? h.section.key("metrics").attr("aria-label", "Metrics").class(card)
      : h.a
          .key("metrics")
          .attrs({ href, "aria-label": "Open Metrics" })
          .class(card, "transition-colors duration-150 hover:border-edge")
  ).children(
    h.div
      .class("flex h-11 items-center gap-2 border-b border-hair bg-raised px-5 text-[14px]")
      .children(
        "Metrics",
        Tag(h, "neutral").children("Last 24 hours"),
        h.span.class("ml-auto").children(Tag(h, "amber").children("Made-up data")),
      ),
    h.div.class("grid grid-cols-1 gap-px sm:grid-cols-3").children(
      figure(
        "Invocations",
        count >= 10_000 ? `${(count / 1_000).toFixed(1)}K` : count.toLocaleString("en-CA"),
        { text: "↗ 19%", bad: false },
        Line(h, {
          points: invocations,
          height: "h-12",
          ago,
          format: (share) => `${Math.round(share * peak)} invocations`,
        }),
      ),
      figure(
        "Duration",
        milliseconds(cpuTime.at(-1)!),
        { text: "↗ 17%", bad: true },
        Line(h, { points: cpuTime, height: "h-12", ago, format: milliseconds }),
      ),
      figure("Errors", "0", undefined, undefined),
    ),
  );
};
