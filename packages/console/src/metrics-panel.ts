// An App's figures over a range, followed live: the Metrics page, with its
// deploys marked, and the card of the last 24 hours under the Overview's graph.
import * as Effect from "effect/Effect";
import * as Schema from "effect/Schema";
import * as Stream from "effect/Stream";
import { Subscription, UiSchema } from "effect/ui";
import { Html } from "effect/ui/html";
import { Chart, type ChartSeries, type ChartSpec } from "./chart.ts";
import { formatTime, formatValue, type Unit } from "./chart-geometry.ts";
import { type ConfigState, DeploysState, Live, MetricsState, workersIn } from "./data.ts";
import { DeployStrip, deploysWithin, shortVersion } from "./deploy-markers.ts";
import {
  BINS,
  type Bins,
  ERROR_OUTCOMES,
  HTTP_ERROR,
  type MetricsFigures,
  MetricsRange,
} from "./metrics.ts";
import type { AppStatus } from "./status.ts";
import { Tag } from "./ui/ui.ts";
import { shortName, WorkerPicker } from "./worker-picker.ts";

const MIB = 1024 * 1024;

// Checked against the panel colour for colour-blind readers, in this order.
const HUES = ["#9875ff", "#c98a2b", "#3f9ad6", "#d6589f"];
// Median, 90% and 99%: hues far enough apart to follow each line, which shades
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

const RANGES = { "24h": "24 hours", "7d": "7 days", "30d": "30 days" } as const;

// Over longer than a day an App has had many Instances: these many are drawn.
const INSTANCES_DRAWN = 4;

// Every Instance, or over a long range those measured most recently.
const drawnOf = ({ instances, step }: MetricsFigures) => {
  if (step <= BINS["24h"].step || instances.length <= INSTANCES_DRAWN) return instances;
  const recent = new Set(
    instances
      .map((instance, i) => ({ instance, i }))
      .toSorted((a, b) => b.instance.last - a.instance.last || b.i - a.i)
      .slice(0, INSTANCES_DRAWN)
      .map(({ instance }) => instance),
  );
  return instances.filter((instance) => recent.has(instance));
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
  stroke: ChartSeries["stroke"] = "solid",
): ChartSeries => ({ name, color, values, total, stroke, peaks: null });

// So that lines are told apart without their colours.
const STROKES = ["solid", "dashed", "dotted", "dash-dot"] as const;

const cut = (name: string) => (name.length > 14 ? `${name.slice(0, 13)}…` : name);

/**
 * The charts of an App's figures. `requests` is empty when nothing was
 * counted, `instances` when no CPU or memory was measured.
 */
export const chartsOf = (
  figures: MetricsFigures,
  names: InstanceNames,
  deploys: DeploysState["deploys"] = [],
) => {
  const markers = deploysWithin(
    deploys,
    figures.start,
    figures.start + figures.bins * figures.step,
  ).map(({ time, version }) => ({ time, label: shortVersion(version) }));
  const drawn = drawnOf(figures);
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
    since: figures.since,
    markers,
    compact: false,
  });
  const percentiles = (
    [
      ["Median", figures.p50, figures.total.p50],
      ["90%", figures.p90, figures.total.p90],
      ["99%", figures.p99, figures.total.p99],
    ] as const
  ).map(([name, values, total], i) =>
    series(
      name,
      RANKS[i]!,
      values,
      total === null ? null : formatValue("duration", total),
      STROKES[i],
    ),
  );
  const rate = figures.count.map((count, bin) => {
    const errors = figures.errors[bin] ?? null;
    return count === null || count === 0 || errors === null ? null : (errors / count) * 100;
  });
  const requests = !figures.total.count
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

  const labels = drawn.map(({ id, version }) => {
    const known = names.find((instance) => instance.id === id);
    return `${known === undefined ? id : `Instance ${known.name}`} · ${cut(version)}`;
  });
  // Entries an id came back with may differ only in their Ceiling.
  const label = (i: number) => {
    const name = labels[i]!;
    const ceilingMb = drawn[i]!.ceilingMb;
    if (labels.indexOf(name) === labels.lastIndexOf(name)) return name;
    return `${name} · ${ceilingMb === null ? "no Ceiling" : formatValue("bytes", ceilingMb * MIB)}`;
  };
  const gauge = (of: "memory" | "cpu", unit: "bytes" | "cpu") =>
    drawn.flatMap((instance, i) => {
      const { mean, max } = instance[of];
      const peak = highest(max);
      if (peak === null) return [];
      return [
        {
          name: label(i),
          color: HUES[i % HUES.length]!,
          // Past the hues, the strokes shift, so no two lines look alike.
          stroke: STROKES[(i + Math.floor(i / HUES.length)) % STROKES.length]!,
          values: mean,
          peaks: max,
          total: `peak ${formatValue(unit, peak)}`,
        },
      ];
    });
  const ceilings = [
    ...new Set(drawn.flatMap(({ ceilingMb }) => (ceilingMb === null ? [] : ceilingMb))),
  ].map((mb) => ({ label: "Ceiling", value: mb * MIB }));
  const memory = gauge("memory", "bytes");
  const cpu = gauge("cpu", "cpu");
  const instances = [
    ...(memory.length === 0 ? [] : [chart("Memory", "bytes", false, memory, ceilings)]),
    ...(cpu.length === 0 ? [] : [chart("CPU, of one core", "cpu", false, cpu)]),
  ];
  return {
    requests,
    instances,
    drawn: drawn.length,
    more: figures.instanceCount - drawn.length,
  };
};

// Each total of the range in words, `—` where nothing is known.
const formattedTotals = ({ total }: MetricsFigures) => {
  const count = (value: number | null) => (value === null ? "—" : value.toLocaleString("en-US"));
  const time = (value: number | null) => (value === null ? "—" : formatValue("duration", value));
  return {
    invocations: count(total.count),
    errors: count(total.errors),
    errorRate:
      total.count === null || total.count === 0 || total.errors === null
        ? "—"
        : formatValue("percent", (total.errors / total.count) * 100),
    p50: time(total.p50),
    p90: time(total.p90),
    p99: time(total.p99),
  };
};

/**
 * The totals of the range, as the page lists them.
 */
export const totalsOf = (figures: MetricsFigures) => {
  const total = formattedTotals(figures);
  return [
    { label: "Invocations", value: total.invocations },
    { label: "Errors", value: total.errors },
    { label: "Error rate", value: total.errorRate },
    { label: "Duration, median", value: total.p50 },
    { label: "Duration, 90%", value: total.p90 },
    { label: "Duration, 99%", value: total.p99 },
  ];
};

const DURATION_MEANS = "How long the Worker ran, not how long a visitor waited.";

// The types organismd or workerd make up, in plain words. An exception's type
// says what it is.
const ERROR_MEANINGS: Record<string, string> = {
  [HTTP_ERROR]: "The Worker answered with an error status, 500 to 599.",
  other:
    "Types past the most that are kept, and names that don't look like an error type, which aren't shown.",
  ...({
    unknown: "The runtime didn't say why it failed.",
    exception: "The Worker threw something it didn't catch, with no type recorded.",
    exceededCpu: "Stopped for using more CPU time than it is allowed.",
    killSwitch: "Stopped because the runtime had switched the Worker off.",
    daemonDown: "The part of the runtime that runs it couldn't be reached.",
    scriptNotFound: "There was no Worker of that name to run.",
    canceled: "Cancelled before it finished, for example because the caller went away.",
    exceededMemory: "Stopped for using more memory than it is allowed.",
    loadShed: "Turned away because the runtime was overloaded.",
    responseStreamDisconnected: "The caller went away while the response was being sent.",
    internalError: "The runtime itself failed.",
    exceededWallTime: "Stopped for running longer than it is allowed.",
    aborted: "Ended by the runtime before it finished.",
  } satisfies Record<(typeof ERROR_OUTCOMES)[number], string>),
};

const ErrorTypes = <M>(
  h: Html.H<M>,
  options: { app: string; figures: MetricsFigures; filtered: boolean; last: string },
) => {
  const { app, figures, filtered, last } = options;
  const types = figures.errorTypes;
  const sum = types?.reduce((total, { count }) => total + count, 0) ?? 0;
  const errors = figures.total.errors ?? 0;
  const count = (value: number) => value.toLocaleString("en-US");
  const none = () => {
    if (types === null) {
      return "This organismd doesn't keep error types. Upgrade it to see which errors happened.";
    }
    // The picked Worker's errors are among the App's, but that it had none
    // doesn't say the App had none.
    if (errors > 0) return "organismd has no types for these errors.";
    if (filtered) return `organismd has no error types for the ${last}.`;
    // With nothing counted there is nothing to say about errors.
    if (!figures.total.count) return `No requests counted in the ${last}.`;
    return mayBeMissing(figures)
      ? `No errors among the requests counted in the ${last}.`
      : `No errors in the ${last}.`;
  };
  const about = [
    filtered && "These are the whole App's errors: types aren't kept for each Worker.",
    !filtered &&
      sum > 0 &&
      sum !== errors &&
      "Their sum can differ from Errors: types are counted by the whole hour, and not from before organismd kept them.",
  ].filter((text) => text !== false);
  return h.section
    .key("errors-by-type")
    .attr("aria-label", "Errors by type")
    .class(PANEL, "flex min-w-0 flex-col gap-3 p-5")
    .children(
      h.div
        .class("flex flex-col gap-1")
        .children(
          h.h3.class("text-[14px] font-medium").children("Errors by type"),
          types !== null &&
            about.map((text) => h.p.key(text).class("text-[12px] text-muted").children(text)),
        ),
      types === null || types.length === 0
        ? h.p.key("none").class("text-[13px] text-muted").children(none())
        : h.ul
            .key("types")
            .class("flex flex-col divide-y divide-hair")
            .children(
              types.map(({ name, count: held }) => {
                const share = (held / sum) * 100;
                const means = ERROR_MEANINGS[name];
                return h.li
                  .key(name)
                  .class("flex flex-col gap-1.5 py-3 first:pt-0 last:pb-0")
                  .children(
                    h.div
                      .class("flex items-baseline justify-between gap-4 text-[13px]")
                      .children(
                        h.span.class("min-w-0 break-all").children(name),
                        h.span
                          .class("shrink-0 tabular-nums")
                          .children(
                            `${count(held)} `,
                            h.span
                              .class("inline-block w-14 text-right text-muted")
                              .children(formatValue("percent", share)),
                          ),
                      ),
                    h.div
                      .attr("aria-hidden", "true")
                      .class("h-1 overflow-hidden rounded-full bg-raised")
                      .children(
                        h.div.class("h-full rounded-full bg-err").attr("style", `width: ${share}%`),
                      ),
                    means !== undefined && h.p.class("text-[12px] text-muted").children(means),
                  );
              }),
            ),
      types !== null &&
        types.length > 0 &&
        h.p
          .key("messages")
          .class("text-[12px] break-words text-muted")
          .children(
            "An admin reads their messages with ",
            h.code.class("text-soft").children(`organismctl app errors ${app}`),
            ".",
          ),
    );
};

// Why there are no figures to draw.
const unread = (state: MetricsState | null, range: MetricsRange): string | undefined => {
  if (state === null) return "Loading metrics…";
  if (state.state === "waiting") {
    return "The console is reading as many Apps' figures as it does at once. These appear when another page stops being watched.";
  }
  if (state.state === "unsupported") {
    return "This organismd doesn't keep metrics. Upgrade it to see this App's figures.";
  }
  if (state.state === "no-range") {
    return `This organismd can't show ${RANGES[range]} of metrics. Upgrade it, or choose 24 hours.`;
  }
  if (state.state === "oversized") {
    return `There is too much data to show for this App's last ${RANGES[range]}.`;
  }
  return state.metrics === null ? "Couldn't read metrics. Retrying." : undefined;
};

type Note = { tag: string | undefined; text: string };

// Whether requests of the range may not be in the figures.
const mayBeMissing = ({ recording, complete, unrecorded, dropped }: MetricsFigures) =>
  !recording || !complete || unrecorded || dropped.batches > 0 || dropped.exporter;

// What organismd or the runtime did not count, if anything.
const uncounted = ({ batches, exporter }: MetricsFigures["dropped"]) => {
  const lost = [
    batches > 0 &&
      (batches === 1
        ? "1 batch of requests wasn't counted"
        : `${batches.toLocaleString("en-US")} batches of requests weren't counted`),
    exporter && "the runtime dropped some requests before sending them",
  ].filter((part) => part !== false);
  if (lost.length === 0) return undefined;
  const said = lost.join(", and ");
  return `${said[0]!.toUpperCase()}${said.slice(1)}, so the counts can be low.`;
};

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
  if (figures.unrecorded) {
    notes.push({
      tag: "Not recording",
      text: "An Instance that is running isn't recorded, so its requests are missing. The next deploy or restart tries again.",
    });
  }
  if (figures.leftOut) {
    notes.push({ tag: "Incomplete", text: "Some stored figures could not be loaded." });
  } else if (!figures.complete) {
    notes.push({
      tag: "Still loading",
      text: "organismd hasn't loaded all the figures it stored, so some are missing for now.",
    });
  }
  const low = uncounted(figures.dropped);
  if (low !== undefined) notes.push({ tag: "Low counts", text: low });
  const { since, start, step } = figures;
  // While figures are still loading, `since` may yet move back.
  if (figures.complete && since !== null && since >= start + step) {
    const from = `Figures start at ${formatTime(since)}.`;
    notes.push({
      tag: undefined,
      text: brief
        ? from
        : `${from} organismd has none from before then: that part of each chart is no data, not no traffic.`,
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
    app: string;
    metrics: MetricsState | null;
    recordRequests: boolean | null;
    filtered: boolean;
    instances: InstanceNames;
    /** 24 hours without one. */
    range?: MetricsRange;
    /** The App's history, `null` or without one until it arrives. */
    deploys?: DeploysState | null;
  },
) => {
  const { metrics: state, recordRequests, filtered, range = "24h", deploys = null } = options;
  const last = `last ${RANGES[range]}`;
  const figures = state?.metrics ?? null;
  const why = unread(state, range);
  const notes = Notes(h, notesOf(state, recordRequests, false));
  if (why !== undefined || figures === null) {
    return h.div
      .class("flex flex-col gap-4")
      .children(notes, h.p.class(PANEL, "p-5 text-[14px] text-muted").children(why ?? ""));
  }
  const charts = chartsOf(figures, options.instances, deploys?.deploys);
  const earlier =
    charts.more > 0
      ? ` Showing the ${charts.drawn} most recent Instances; ${charts.more} more ran in this range.`
      : "";
  const whole = filtered ? " The whole App's: its Workers share one Instance." : "";
  const captions: Record<string, string> = {
    Duration: DURATION_MEANS,
    Memory: `Each Instance's mean, and its peak on hover.${whole}${earlier}`,
    "CPU, of one core": `Each Instance's mean, and its peak on hover.${whole}${earlier}`,
  };
  const panels = (specs: ChartSpec[]) =>
    h.div
      .class("grid grid-cols-1 gap-3 xl:grid-cols-2")
      .children(specs.map((spec) => Panel(h, spec, captions[spec.label], WIDE.has(spec.label))));

  const marked =
    deploys !== null &&
    h.section
      .key("deploys")
      .attr("aria-label", "Deploys in range")
      .class(PANEL, "flex min-w-0 flex-col gap-2 p-5")
      .children(
        h.h3.class("text-[14px] font-medium").children("Deploys"),
        deploys.state === "ready"
          ? DeployStrip(h, {
              key: "strip",
              props: {
                history: deploys.deploys,
                start: figures.start,
                end: figures.start + figures.bins * figures.step,
              },
            })
          : h.p
              .class("text-[12px] text-muted")
              .children(
                deploys.state === "failed"
                  ? "Couldn't read deploy history, so no deploys are marked. Retrying."
                  : "This organismd doesn't record deploys, so none are marked.",
              ),
      );

  return h.div.class("flex flex-col gap-5").children(
    notes,
    marked,
    charts.requests.length === 0
      ? h.p
          .key("nothing")
          .class(PANEL, "p-5 text-[14px] text-muted")
          .children(`No requests counted in the ${last}.`)
      : [
          h.dl
            .key("totals")
            .attr("aria-label", `Totals, ${last}`)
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
    // The App's, so it shows though the picked Worker counted nothing.
    ErrorTypes(h, { app: options.app, figures, filtered, last }),
    charts.instances.length === 0
      ? h.p
          .key("unmeasured")
          .class(PANEL, "p-5 text-[14px] text-muted")
          .children(
            `No CPU or memory measured in the ${last}. organismd measures neither with limits.mode set to none.`,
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
    since: figures.since,
    markers: [],
    compact: true,
  });
  const total = formattedTotals(figures);
  return [
    {
      label: "Invocations",
      value: total.invocations,
      spec: chart("Invocations", "count", true, series("Invocations", HUES[0]!, figures.count)),
    },
    {
      label: "Duration, median",
      value: total.p50,
      spec: chart("Duration, median", "duration", false, series("Median", RANKS[0]!, figures.p50)),
    },
    {
      label: "Errors",
      value: total.errors,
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
    unread(state, "24h") ??
    (figures !== null && !figures.total.count
      ? "No requests counted in the last 24 hours."
      : undefined);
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
                          .attr("title", label === "Duration, median" ? DURATION_MEANS : undefined)
                          .children(label === "Duration, median" && "Run time, not visitor wait"),
                      ),
                    Chart(h, { key: label, props: { spec } }),
                  ),
              ),
            ),
    );
};

const MetricsMessage = UiSchema.TaggedEnum({ ReceivedMetrics: { metrics: MetricsState } });

const PageMessage = UiSchema.TaggedEnum({
  ReceivedMetrics: { metrics: MetricsState },
  ReceivedDeploys: { deploys: DeploysState },
});

const Followed = {
  app: Schema.String,
  /** A script, or `null` for all Workers. */
  worker: Schema.NullOr(Schema.String),
  recordRequests: Schema.NullOr(Schema.Boolean),
};

const Model = Schema.Struct({ metrics: Schema.NullOr(MetricsState) });

const figuresOf = (app: string, worker: string | null, range: MetricsRange) =>
  Stream.unwrap(Effect.map(Live, (live) => live.metrics({ app, worker, range })));

const follow = ({ app, worker }: { app: string; worker: string | null }) =>
  Subscription.make("metrics", JSON.stringify([app, worker]), () =>
    figuresOf(app, worker, "24h").pipe(
      Stream.map((metrics) => MetricsMessage.ReceivedMetrics({ metrics })),
    ),
  );

/**
 * Follows the figures of an App or one of its Workers over a range, and the
 * App's deploys, for as long as the page shows them. Key it by all three.
 */
export const AppMetrics = Html.component({
  name: "AppMetrics",
  props: Schema.Struct({
    ...Followed,
    range: MetricsRange,
    instances: Schema.Array(Schema.Struct({ id: Schema.String, name: Schema.String })),
  }),
  model: Schema.Struct({
    metrics: Schema.NullOr(MetricsState),
    deploys: Schema.NullOr(DeploysState),
  }),
  message: PageMessage,
}).make({
  init: () => ({ metrics: null, deploys: null }),
  update: {
    ReceivedMetrics: ($, { metrics }) => $.evolve({ metrics: () => metrics }),
    ReceivedDeploys: ($, { deploys }) => $.evolve({ deploys: () => deploys }),
  },
  subscriptions: ({ props }) => [
    Subscription.make("metrics", JSON.stringify([props.app, props.worker, props.range]), () =>
      figuresOf(props.app, props.worker, props.range).pipe(
        Stream.map((metrics) => PageMessage.ReceivedMetrics({ metrics })),
      ),
    ),
    // Counted by the connection, so leaving ends it for nobody else.
    Subscription.make("deploys", props.app, (app) =>
      Stream.unwrap(Effect.map(Live, (live) => live.deploys(app))).pipe(
        Stream.map((deploys) => PageMessage.ReceivedDeploys({ deploys })),
      ),
    ),
  ],
  view: (h, { metrics, deploys }) =>
    MetricsView(h, {
      app: h.props.app,
      metrics,
      deploys,
      range: h.props.range,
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

const RangePicker = <M>(h: Html.H<M>, range: MetricsRange, onSelect: (range: MetricsRange) => M) =>
  h.div
    .attrs({ role: "group", "aria-label": "Range" })
    .class("flex shrink-0 self-start rounded-[8px] border border-hair bg-panel p-1 text-[13px]")
    .children(
      MetricsRange.literals.map((value) =>
        h.button
          .key(value)
          .attrs({ type: "button", "aria-pressed": value === range ? "true" : "false" })
          .class(
            "min-h-9 cursor-pointer rounded-[5px] px-3 transition-colors",
            value === range ? "bg-raised text-ink" : "text-muted hover:text-soft",
          )
          .on("click", onSelect(value))
          .children(RANGES[value]),
      ),
    );

/**
 * The Metrics page: a range and a Worker picker, and the picked Worker's
 * figures or all Workers'. A script the App no longer has means all.
 */
export const MetricsPage = <M>(
  h: Html.H<M>,
  options: {
    app: AppStatus;
    config: ConfigState;
    worker: string | undefined;
    range: MetricsRange;
    onSelectWorker: (script: string | undefined) => M;
    onSelectRange: (range: MetricsRange) => M;
  },
) => {
  const { app, config, range, onSelectWorker, onSelectRange } = options;
  const workers = workersIn(config).filter(({ role }) => role !== "router");
  const gone = config._tag === "Ready" && !workers.some(({ script }) => script === options.worker);
  const worker = gone ? undefined : options.worker;
  const picker = WorkerPicker(h, { app: app.name, workers, worker, onSelect: onSelectWorker });
  return h.div.class("flex flex-col gap-5").children(
    RangePicker(h, range, onSelectRange),
    picker !== undefined &&
      h.div
        .key("picker")
        .class("shrink-0 overflow-hidden rounded-[12px] border border-hair [&>header]:border-b-0")
        .children(picker),
    AppMetrics(h, {
      key: JSON.stringify([app.name, worker ?? null, range]),
      props: {
        app: app.name,
        worker: worker ?? null,
        range,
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
