// An App's figures over the last 24 hours, followed live: the Metrics page, and
// the card under the Overview's graph.
import * as Effect from "effect/Effect";
import * as Schema from "effect/Schema";
import * as Stream from "effect/Stream";
import { Subscription, UiSchema } from "effect/ui";
import { Html } from "effect/ui/html";
import { Chart, type ChartSeries, type ChartSpec } from "./chart.ts";
import { formatTime, formatValue, type Unit } from "./chart-geometry.ts";
import { type ConfigState, Live, MetricsState, workersIn } from "./data.ts";
import type { Bins, MetricsFigures } from "./metrics.ts";
import type { AppStatus } from "./status.ts";
import { Tag } from "./ui/ui.ts";
import { shortName, WorkerPicker } from "./worker-picker.ts";

const MIB = 1024 * 1024;

// Checked against the panel colour for colour-blind readers, in this order.
const HUES = ["#9875ff", "#c98a2b", "#3f9ad6", "#d6589f"];
// Half, 90% and 99%: hues far enough apart to follow each line, which shades
// of one hue were not.
const RANKS = [HUES[2]!, HUES[0]!, HUES[3]!];
const ERROR = "var(--color-err)";
const REST = "var(--color-muted)";

const TRIGGER_NAMES = {
  http: "HTTP",
  service: "Service binding",
  queue: "Queue",
  cron: "Cron",
  other: "Other",
};
const TRIGGER_COLORS = {
  http: HUES[0]!,
  service: HUES[1]!,
  queue: HUES[2]!,
  cron: HUES[3]!,
  other: REST,
};
const STATUS_COLORS = {
  "1xx": HUES[3]!,
  "2xx": HUES[0]!,
  "3xx": HUES[2]!,
  "4xx": HUES[1]!,
  "5xx": ERROR,
  none: REST,
};

/** An Instance's name in the App status, for those still in it. */
export type InstanceNames = readonly { id: string; name: string }[];

const sum = (values: Bins) => values.reduce<number>((total, value) => total + (value ?? 0), 0);

const highest = (values: Bins) =>
  values.reduce<number | null>(
    (max, value) => (value === null ? max : Math.max(max ?? 0, value)),
    null,
  );

const series = (
  name: string,
  color: string,
  values: Bins,
  total: string | null = formatValue("count", sum(values)),
): ChartSeries => ({ name, color, values, total, dashed: false, peaks: null });

const cut = (name: string) => (name.length > 14 ? `${name.slice(0, 13)}…` : name);

/**
 * The charts of an App's figures. `requests` is empty when nothing was
 * counted, `instances` when no CPU or memory was measured.
 */
export const chartsOf = (figures: MetricsFigures, names: InstanceNames) => {
  const chart = (
    label: string,
    unit: Unit,
    stacked: boolean,
    lines: ChartSeries[],
    limits: ChartSpec["limits"] = [],
  ): ChartSpec => ({
    label,
    unit,
    stacked,
    start: figures.start,
    step: figures.step,
    bins: figures.bins,
    partial: figures.partial,
    series: lines,
    limits,
    markers: [],
    compact: false,
  });
  const percentiles = (
    [
      ["Half", figures.p50, figures.total.p50],
      ["90%", figures.p90, figures.total.p90],
      ["99%", figures.p99, figures.total.p99],
    ] as const
  ).map(([name, values, total], i) =>
    series(name, RANKS[i]!, values, total === null ? null : formatValue("duration", total)),
  );
  const rate = figures.count.map((count, bin) => {
    const errors = figures.errors[bin] ?? null;
    return count === null || count === 0 || errors === null ? null : (errors / count) * 100;
  });
  const requests =
    figures.total.count === null
      ? []
      : [
          chart(
            "Invocations by Version",
            "count",
            true,
            figures.versions.map(({ name, count }, i) =>
              name === "other"
                ? series("Other", REST, count)
                : series(cut(name), HUES[i % HUES.length]!, count),
            ),
          ),
          chart(
            "Invocations by trigger",
            "count",
            true,
            figures.triggers.map(({ name, count }) =>
              series(TRIGGER_NAMES[name], TRIGGER_COLORS[name], count),
            ),
          ),
          chart(
            "Responses by status",
            "count",
            true,
            figures.statuses.map(({ name, count }) =>
              series(name === "none" ? "No response" : name, STATUS_COLORS[name], count),
            ),
          ),
          chart("Errors", "count", true, [series("Errors", ERROR, figures.errors)]),
          chart("Error rate", "percent", false, [series("Error rate", ERROR, rate, null)]),
          chart("Duration", "duration", false, percentiles),
        ];

  const labels = figures.instances.map(({ id, version }) => {
    const known = names.find((instance) => instance.id === id);
    return `${known === undefined ? id : `Instance ${known.name}`} · ${cut(version)}`;
  });
  // Entries an id came back with may differ only in their Ceiling.
  const label = (i: number) => {
    const name = labels[i]!;
    const ceilingMb = figures.instances[i]!.ceilingMb;
    if (labels.indexOf(name) === labels.lastIndexOf(name)) return name;
    return `${name} · ${ceilingMb === null ? "no Ceiling" : formatValue("bytes", ceilingMb * MIB)}`;
  };
  const gauge = (of: "memory" | "cpu", unit: "bytes" | "cpu") =>
    figures.instances.flatMap((instance, i) => {
      const { mean, max } = instance[of];
      const peak = highest(max);
      if (peak === null) return [];
      return [
        {
          name: label(i),
          color: HUES[i % HUES.length]!,
          // Past the hues, dashes tell the Instances apart.
          dashed: Math.floor(i / HUES.length) % 2 === 1,
          values: mean,
          peaks: max,
          total: `peak ${formatValue(unit, peak)}`,
        },
      ];
    });
  const ceilings = [
    ...new Set(figures.instances.flatMap(({ ceilingMb }) => (ceilingMb === null ? [] : ceilingMb))),
  ].map((mb) => ({ label: "Ceiling", value: mb * MIB }));
  const memory = gauge("memory", "bytes");
  const cpu = gauge("cpu", "cpu");
  const instances = [
    ...(memory.length === 0 ? [] : [chart("Memory", "bytes", false, memory, ceilings)]),
    ...(cpu.length === 0 ? [] : [chart("CPU, of one core", "cpu", false, cpu)]),
  ];
  return { requests, instances };
};

/**
 * The totals of the range, `—` where nothing was counted.
 */
export const totalsOf = ({ total }: MetricsFigures) => {
  const count = (value: number | null) => (value === null ? "—" : value.toLocaleString("en-US"));
  const time = (value: number | null) => (value === null ? "—" : formatValue("duration", value));
  return [
    { label: "Invocations", value: count(total.count) },
    { label: "Errors", value: count(total.errors) },
    {
      label: "Error rate",
      value:
        total.count === null || total.count === 0 || total.errors === null
          ? "—"
          : formatValue("percent", (total.errors / total.count) * 100),
    },
    { label: "Duration, half", value: time(total.p50) },
    { label: "Duration, 90%", value: time(total.p90) },
    { label: "Duration, 99%", value: time(total.p99) },
  ];
};

const DURATION_MEANS = "How long the Worker ran, not how long a visitor waited.";

// Why there are no figures to draw.
const unread = (state: MetricsState | null): string | undefined => {
  if (state === null) return "Loading metrics…";
  if (state.state === "unsupported") {
    return "This organismd doesn't keep metrics. Upgrade it to see this App's figures.";
  }
  if (state.state === "oversized") {
    return "There is too much data to show for this App's last 24 hours.";
  }
  return state.metrics === null ? "Couldn't read metrics. Retrying." : undefined;
};

type Note = { tag: string | undefined; text: string };

// What a reader has to know before believing the figures.
const notesOf = (
  state: MetricsState | null,
  recordRequests: boolean | null,
  brief: boolean,
): Note[] => {
  const figures = state?.metrics ?? null;
  const notes: Note[] = [];
  if (state?.stale && state.readAt !== null) {
    notes.push({
      tag: "Not updating",
      text: `Couldn't refresh. These figures are from ${formatTime(state.readAt)}. Retrying.`,
    });
  }
  if (recordRequests === false || figures?.recording === false) {
    const how =
      "New requests aren't counted. To turn recording on, set recordRequests: true in the App's organism settings and deploy.";
    notes.push({
      tag: "Recording off",
      text: brief
        ? how
        : `${how} Figures from before are kept, and recording doesn't affect CPU or memory.`,
    });
  }
  if (figures === null) return notes;
  if (figures.dropped.batches > 0 || figures.dropped.exporter) {
    notes.push({
      tag: "Low counts",
      text: "Some requests went uncounted while this App was saturated, so the counts can be low.",
    });
  }
  const { since, start, step } = figures;
  if (since !== null && since >= start + step) {
    const from = `Figures start at ${formatTime(since)}.`;
    notes.push({
      tag: undefined,
      text: brief ? from : `${from} organismd has none from before then.`,
    });
  }
  return notes;
};

const Notes = <M>(h: Html.H<M>, notes: readonly Note[]) =>
  notes.map(({ tag, text }) =>
    h.p
      .key(text)
      .class("flex flex-wrap items-center gap-x-3 gap-y-2 text-[13px] text-muted")
      .children(tag !== undefined && Tag(h, "amber").children(tag), h.span.children(text)),
  );

const PANEL = "rounded-[12px] border border-hair bg-panel";

const Panel = <M>(h: Html.H<M>, spec: ChartSpec, caption: string | undefined, wide: boolean) =>
  h.section
    .key(spec.label)
    .attr("aria-label", spec.label)
    .class(PANEL, "flex min-w-0 flex-col gap-3 p-5", wide && "xl:col-span-2")
    .children(
      h.div
        .class("flex flex-col gap-1")
        .children(
          h.h3.class("text-[14px] font-medium").children(spec.label),
          caption !== undefined && h.p.class("text-[12px] text-muted").children(caption),
        ),
      Chart(h, { key: spec.label, props: { spec } }),
    );

const WIDE = new Set(["Invocations by Version", "Duration"]);

/**
 * The Metrics page's figures, or why there are none; `null` until a frame
 * arrives. `recordRequests` is the App status's, `null` if it doesn't say, and
 * `filtered` is whether one Worker's requests are shown.
 */
export const MetricsView = <M>(
  h: Html.H<M>,
  options: {
    metrics: MetricsState | null;
    recordRequests: boolean | null;
    filtered: boolean;
    instances: InstanceNames;
  },
) => {
  const { metrics: state, recordRequests, filtered } = options;
  const figures = state?.metrics ?? null;
  const why = unread(state);
  const notes = Notes(h, notesOf(state, recordRequests, false));
  if (why !== undefined || figures === null) {
    return h.div
      .class("flex flex-col gap-4")
      .children(notes, h.p.class(PANEL, "p-5 text-[14px] text-muted").children(why ?? ""));
  }
  const charts = chartsOf(figures, options.instances);
  const whole = filtered ? " The whole App's: its Workers share one Instance." : "";
  const captions: Record<string, string> = {
    Duration: DURATION_MEANS,
    Memory: `Each Instance's mean, and its peak on hover.${whole}`,
    "CPU, of one core": `Each Instance's mean, and its peak on hover.${whole}`,
  };
  const panels = (specs: ChartSpec[]) =>
    h.div
      .class("grid grid-cols-1 gap-3 xl:grid-cols-2")
      .children(specs.map((spec) => Panel(h, spec, captions[spec.label], WIDE.has(spec.label))));

  return h.div.class("flex flex-col gap-5").children(
    notes,
    charts.requests.length === 0
      ? h.p
          .key("nothing")
          .class(PANEL, "p-5 text-[14px] text-muted")
          .children("No requests counted in the last 24 hours.")
      : [
          h.dl
            .key("totals")
            .attr("aria-label", "Totals, last 24 hours")
            .class(
              "grid grid-cols-2 gap-px overflow-hidden rounded-[12px] border border-hair bg-hair sm:grid-cols-3 2xl:grid-cols-6",
            )
            .children(
              totalsOf(figures).map(({ label, value }) =>
                h.div
                  .key(label)
                  .class("flex min-w-0 flex-col gap-1 bg-panel px-5 py-4")
                  .children(
                    h.dt.class("text-[13px] text-muted").children(label),
                    h.dd
                      .class(
                        "text-[24px] leading-tight font-semibold tracking-[-0.045em] tabular-nums",
                      )
                      .children(value),
                  ),
              ),
            ),
          h.p.key("duration-means").class("-mt-3 text-[12px] text-muted").children(DURATION_MEANS),
          panels(charts.requests).key("requests"),
        ],
    charts.instances.length === 0
      ? h.p
          .key("unmeasured")
          .class(PANEL, "p-5 text-[14px] text-muted")
          .children(
            "No CPU or memory measured in the last 24 hours. organismd measures neither with limits.mode set to none.",
          )
      : panels(charts.instances).key("instances"),
    figures.partial !== null &&
      h.p
        .key("partial")
        .class("text-[12px] text-muted")
        .children("The shaded end of each chart is still filling."),
  );
};

/**
 * What the Overview's card draws: invocations, half the durations and errors.
 */
export const cardChartsOf = (figures: MetricsFigures) => {
  const chart = (label: string, unit: Unit, stacked: boolean, line: ChartSeries): ChartSpec => ({
    label,
    unit,
    stacked,
    start: figures.start,
    step: figures.step,
    bins: figures.bins,
    partial: figures.partial,
    series: [line],
    limits: [],
    markers: [],
    compact: true,
  });
  const [invocations, errors, , half] = totalsOf(figures);
  return [
    {
      label: "Invocations",
      value: invocations!.value,
      spec: chart("Invocations", "count", true, series("Invocations", HUES[0]!, figures.count)),
    },
    {
      label: "Duration, half",
      value: half!.value,
      spec: chart("Duration, half", "duration", false, series("Half", RANKS[0]!, figures.p50)),
    },
    {
      label: "Errors",
      value: errors!.value,
      spec: chart("Errors", "count", true, series("Errors", ERROR, figures.errors)),
    },
  ];
};

/**
 * The card under the Overview's graph: the last 24 hours of `worker`, a
 * Worker's name, opening the Metrics page at `href`.
 */
export const CardView = <M>(
  h: Html.H<M>,
  options: {
    metrics: MetricsState | null;
    recordRequests: boolean | null;
    worker: string | null;
    href: string;
  },
) => {
  const { metrics: state, recordRequests, worker, href } = options;
  const figures = state?.metrics ?? null;
  const why =
    unread(state) ??
    (figures?.total.count === null ? "No requests counted in the last 24 hours." : undefined);
  const notes = notesOf(state, recordRequests, true);
  return h.section
    .attr("aria-label", "Metrics")
    .class("shrink-0 rounded-[12px] border border-hair bg-panel")
    .children(
      h.a
        .attrs({ href, "aria-label": "Open Metrics" })
        .class(
          "flex min-h-11 flex-wrap items-center gap-x-2 gap-y-1 rounded-t-[11px] border-b border-hair bg-raised px-5 py-2 text-[14px] transition-colors duration-150 hover:text-soft",
        )
        .children(
          "Metrics",
          Tag(h, "neutral").children("Last 24 hours"),
          worker !== null && h.span.class("min-w-0 truncate text-muted").children(worker),
          h.span.class("ml-auto text-[12px] text-muted").children("Open →"),
        ),
      notes.length > 0 &&
        h.div.key("notes").class("flex flex-col gap-2 px-5 pt-3").children(Notes(h, notes)),
      why !== undefined || figures === null
        ? h.p
            .key("why")
            // As tall as the figures, so that their arrival moves nothing.
            .class("min-h-[249px] p-5 text-[14px] text-muted sm:min-h-[147px]")
            .children(why ?? "")
        : h.div
            .key("figures")
            .class("grid grid-cols-1 sm:grid-cols-3")
            .children(
              cardChartsOf(figures).map(({ label, value, spec }) =>
                h.div
                  .key(label)
                  // A row on a phone, its figure beside its chart, so that
                  // the card leaves the graph its room.
                  .class(
                    "grid min-w-0 grid-cols-[12rem_minmax(0,1fr)] items-end pt-2 pb-px not-first:border-t not-first:border-hair sm:flex sm:flex-col sm:items-stretch sm:gap-1 sm:pt-3 sm:not-first:border-t-0 sm:not-first:border-l",
                  )
                  .children(
                    h.a
                      // The header is the card's link for keyboards.
                      .attrs({ href, tabindex: "-1" })
                      .class("flex flex-1 flex-col gap-1 px-3 sm:px-5")
                      .children(
                        h.span.class("text-[13px] text-muted").children(label),
                        h.span
                          .class(
                            "text-[20px] leading-tight font-semibold tracking-[-0.045em] tabular-nums sm:text-[24px]",
                          )
                          .children(value),
                        h.span
                          .class("min-h-4 text-[11px] leading-snug text-muted")
                          .attr("title", label === "Duration, half" ? DURATION_MEANS : undefined)
                          .children(label === "Duration, half" && "Run time, not visitor wait"),
                      ),
                    Chart(h, { key: label, props: { spec } }),
                  ),
              ),
            ),
    );
};

const MetricsMessage = UiSchema.TaggedEnum({ ReceivedMetrics: { metrics: MetricsState } });

const Followed = {
  app: Schema.String,
  /** A script, or `null` for all Workers. */
  worker: Schema.NullOr(Schema.String),
  recordRequests: Schema.NullOr(Schema.Boolean),
};

const Model = Schema.Struct({ metrics: Schema.NullOr(MetricsState) });

const follow = ({ app, worker }: { app: string; worker: string | null }) =>
  Subscription.make("metrics", JSON.stringify([app, worker]), () =>
    Stream.unwrap(Effect.map(Live, (live) => live.metrics({ app, worker, range: "24h" }))).pipe(
      Stream.map((metrics) => MetricsMessage.ReceivedMetrics({ metrics })),
    ),
  );

/**
 * Follows the figures of an App or one of its Workers for as long as the page
 * shows them. Key it by both.
 */
export const AppMetrics = Html.component({
  name: "AppMetrics",
  props: Schema.Struct({
    ...Followed,
    instances: Schema.Array(Schema.Struct({ id: Schema.String, name: Schema.String })),
  }),
  model: Model,
  message: MetricsMessage,
}).make({
  init: () => ({ metrics: null }),
  update: { ReceivedMetrics: (_, { metrics }) => ({ metrics }) },
  subscriptions: ({ props }) => [follow(props)],
  view: (h, { metrics }) =>
    MetricsView(h, {
      metrics,
      recordRequests: h.props.recordRequests,
      filtered: h.props.worker !== null,
      instances: h.props.instances,
    }),
});

/**
 * {@link CardView}, following its figures. Key it by App and Worker.
 */
export const AppMetricsCard = Html.component({
  name: "AppMetricsCard",
  props: Schema.Struct({ ...Followed, name: Schema.NullOr(Schema.String), href: Schema.String }),
  model: Model,
  message: MetricsMessage,
}).make({
  init: () => ({ metrics: null }),
  update: { ReceivedMetrics: (_, { metrics }) => ({ metrics }) },
  subscriptions: ({ props }) => [follow(props)],
  view: (h, { metrics }) =>
    CardView(h, {
      metrics,
      recordRequests: h.props.recordRequests,
      worker: h.props.name,
      href: h.props.href,
    }),
});

/**
 * The Metrics page: a Worker picker, and the picked Worker's figures or all
 * Workers'. A script the App no longer has means all.
 */
export const MetricsPage = <M>(
  h: Html.H<M>,
  options: {
    app: AppStatus;
    config: ConfigState;
    worker: string | undefined;
    onSelectWorker: (script: string | undefined) => M;
  },
) => {
  const { app, config, onSelectWorker } = options;
  const workers = workersIn(config).filter(({ role }) => role !== "router");
  const gone = config._tag === "Ready" && !workers.some(({ script }) => script === options.worker);
  const worker = gone ? undefined : options.worker;
  const picker = WorkerPicker(h, { app: app.name, workers, worker, onSelect: onSelectWorker });
  return h.div.class("flex flex-col gap-5").children(
    picker !== undefined &&
      h.div
        .key("picker")
        .class("shrink-0 overflow-hidden rounded-[12px] border border-hair [&>header]:border-b-0")
        .children(picker),
    AppMetrics(h, {
      key: JSON.stringify([app.name, worker ?? null]),
      props: {
        app: app.name,
        worker: worker ?? null,
        recordRequests: app.recordRequests ?? null,
        instances: app.instances.map(({ id, name }) => ({ id, name })),
      },
    }),
  );
};

/**
 * The Overview's card of `worker`, the selected script.
 */
export const MetricsCard = <M>(
  h: Html.H<M>,
  { app, worker, href }: { app: AppStatus; worker: string; href: string },
) =>
  AppMetricsCard(h, {
    key: JSON.stringify([app.name, worker]),
    props: {
      app: app.name,
      worker,
      recordRequests: app.recordRequests ?? null,
      // An App with one Worker has no other to mistake it for.
      name: app.workers.length > 1 ? shortName(app.name, { role: "member", script: worker }) : null,
      href,
    },
  });
