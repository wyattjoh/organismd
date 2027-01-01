// The console's chart: stacked bars or lines over a time axis, read out bin by
// bin under the pointer or with the arrow keys.
import * as Schema from "effect/Schema";
import * as Stream from "effect/Stream";
import { Mount, UiSchema } from "effect/ui";
import { Html } from "effect/ui/html";
import {
  barsOf,
  formatBin,
  formatTick,
  formatTime,
  formatValue,
  highestOf,
  highestStack,
  linePath,
  loneBins,
  scaleOf,
  timeTicks,
  xOf,
  yOf,
} from "./chart-geometry.ts";
import { watchLayout } from "./ui/layout.ts";

const Values = Schema.Array(Schema.NullOr(Schema.Number));

/**
 * One line, or one part of each stacked bar.
 */
export const ChartSeries = Schema.Struct({
  name: Schema.String,
  color: Schema.String,
  stroke: Schema.Literals(["solid", "dashed", "dotted", "dash-dot"]),
  values: Values,
  /** The most each bin's figure reached, where the figure is a mean. */
  peaks: Schema.NullOr(Values),
  /** What the legend says beside the name. */
  total: Schema.NullOr(Schema.String),
});

/**
 * Decoded type of {@link ChartSeries}.
 */
export type ChartSeries = typeof ChartSeries.Type;

const Labelled = Schema.Struct({ label: Schema.String, value: Schema.Number });

/**
 * A chart: any number of bins, from `start` every `step` milliseconds.
 */
export const ChartSpec = Schema.Struct({
  label: Schema.String,
  unit: Schema.Literals(["count", "percent", "duration", "bytes", "cpu"]),
  stacked: Schema.Boolean,
  start: Schema.Number,
  step: Schema.Number,
  bins: Schema.Number,
  /** The bin still filling, if any. */
  partial: Schema.NullOr(Schema.Number),
  series: Schema.Array(ChartSeries),
  /** Levels drawn across the chart, such as a Ceiling. */
  limits: Schema.Array(Labelled),
  /** Before this nothing was kept, which is not nothing counted. */
  since: Schema.NullOr(Schema.Number),
  /** Times drawn down it, each named in its bin's reading. */
  markers: Schema.Array(Schema.Struct({ time: Schema.Number, label: Schema.String })),
  /** A small chart with no axes or legend, in a card. */
  compact: Schema.Boolean,
});

/**
 * Decoded type of {@link ChartSpec}.
 */
export type ChartSpec = typeof ChartSpec.Type;

// The bins with a figure in some series.
const counted = ({ bins, series }: ChartSpec) =>
  Array.from({ length: bins }, (_, bin) => bin).filter((bin) =>
    series.some(({ values }) => (values[bin] ?? null) !== null),
  );

// The bins wholly before anything was kept.
const unkept = ({ since, start, step, bins }: ChartSpec) =>
  since === null ? 0 : Math.min(Math.max(Math.floor((since - start) / step), 0), bins);

// CPU and memory are sampled, not counted.
const absent = (spec: ChartSpec, bin: number) => {
  if (bin < unkept(spec)) return "no data";
  return spec.unit === "bytes" || spec.unit === "cpu" ? "not measured" : "nothing counted";
};

// The markers in the range, by the bin that holds each, in time order.
const marked = ({ markers, start, step, bins }: ChartSpec) => {
  const held = new Map<number, { time: number; label: string }[]>();
  for (const marker of markers.toSorted((a, b) => a.time - b.time)) {
    const bin = Math.floor((marker.time - start) / step);
    if (bin < 0 || bin >= bins) continue;
    held.set(bin, [...(held.get(bin) ?? []), marker]);
  }
  return held;
};

// In pixels, the least room between two deploy lines: nearer ones share the
// first's. A plot not yet measured is taken to be a phone's.
const LINE_GAP = 6;
const NARROW = 250;

// Where the deploy lines go, as shares of the way across a plot `width` pixels
// wide.
const markerLines = (spec: ChartSpec, width: number) => {
  const lines: number[] = [];
  for (const { time } of [...marked(spec).values()].flat()) {
    const at = (time - spec.start) / (spec.bins * spec.step);
    if (lines.length === 0 || (at - lines.at(-1)!) * width >= LINE_GAP) lines.push(at);
  }
  return lines;
};

const deployed = ({ time, label }: { time: number; label: string }) =>
  `${label} at ${formatTime(time)}`;

const reading = (spec: ChartSpec, series: ChartSeries, bin: number) => {
  const value = series.values[bin] ?? null;
  if (value === null) return absent(spec, bin);
  const peak = series.peaks?.[bin] ?? null;
  const text = formatValue(spec.unit, value);
  return peak === null ? text : `${text}, peak ${formatValue(spec.unit, peak)}`;
};

const whenOf = (spec: ChartSpec, bin: number) => {
  const time = formatBin(spec.start + bin * spec.step, spec.step);
  return bin === spec.partial ? `${time}, still filling` : time;
};

/**
 * What a bin holds, in words.
 */
export const readout = (spec: ChartSpec, bin: number): string =>
  [
    whenOf(spec, bin),
    ...spec.series.map((series) => `${series.name}: ${reading(spec, series, bin)}`),
    ...(marked(spec).get(bin) ?? []).map((marker) => `Deploy: ${deployed(marker)}`),
  ].join(". ");

/**
 * The chart in words, for those who can't see it.
 */
export const summary = (spec: ChartSpec): string => {
  const bins = counted(spec);
  const range = `${formatTime(spec.start)} to ${formatTime(spec.start + spec.bins * spec.step)}`;
  const marks = [...marked(spec).values()].reduce((sum, held) => sum + held.length, 0);
  const notes = [
    ...(unkept(spec) === 0 ? [] : [`No data before ${formatTime(spec.since!)}`]),
    ...(marks === 0 ? [] : [`${marks} ${marks === 1 ? "deploy" : "deploys"} marked`]),
  ];
  if (bins.length === 0) {
    return `${[`${spec.label}, ${range}`, "Nothing counted", ...notes].join(". ")}.`;
  }
  const series = spec.series.map(({ name, values, total, peaks }) => {
    // A series with peaks says its peak: the highest of its means beside it
    // would read as a second, lower one.
    if (peaks !== null && total !== null) return `${name}: ${total}`;
    const highest = formatValue(spec.unit, highestOf([values]));
    return `${name}: ${total === null ? "" : `${total}, `}highest ${highest}`;
  });
  const limits = spec.limits.map(({ label, value }) => `${label} ${formatValue(spec.unit, value)}`);
  return `${spec.label}, ${range}. ${[...series, ...limits, ...notes].join(". ")}.`;
};

/**
 * The bin a key moves to from `active`, `null` to put the reading away, or
 * `undefined` for a key that means nothing here.
 */
export const binForKey = (
  key: string,
  active: number | null,
  bins: number,
): number | null | undefined => {
  if (bins === 0) return undefined;
  if (key === "Escape") return active === null ? undefined : null;
  if (key === "Home") return 0;
  if (key === "End") return bins - 1;
  if (key === "ArrowLeft") return Math.max((active ?? bins) - 1, 0);
  if (key === "ArrowRight") return Math.min((active ?? -1) + 1, bins - 1);
  return undefined;
};

// The most series a tooltip names; it can't be scrolled.
const ROWS = 8;

// A line's dashes, in pixels.
const DASHES = { solid: "none", dashed: "5 3", dotted: "2 2", "dash-dot": "7 2 2 2" } as const;

const Mark = <M>(h: Html.H<M>, { color, stroke }: ChartSeries) =>
  stroke === "solid"
    ? h.span
        .attr("aria-hidden", "true")
        .class("size-2 shrink-0 rounded-full")
        .style({ background: color })
    : h.svg
        .attrs({ "aria-hidden": "true", viewBox: "0 0 16 2" })
        .class("h-0.5 w-4 shrink-0")
        .children(
          h.path.attrs({
            d: "M0,1H16",
            stroke: color,
            "stroke-width": "2",
            "stroke-dasharray": DASHES[stroke],
          }),
        );

const Legend = <M>(h: Html.H<M>, series: readonly ChartSeries[]) =>
  h.ul.class("flex flex-wrap gap-x-5 gap-y-1 text-[12px]").children(
    series.map((entry) =>
      h.li
        .key(entry.name)
        .class("flex min-w-0 items-center gap-2")
        .children(
          Mark(h, entry),
          h.span.class("truncate text-muted").children(entry.name),
          entry.total !== null &&
            h.span.class("whitespace-nowrap tabular-nums").children(entry.total),
        ),
    ),
  );

const Tooltip = <M>(h: Html.H<M>, spec: ChartSpec, bin: number) => {
  // Series with no figure here would only crowd out those with one.
  const held = spec.series.filter((series) => (series.values[bin] ?? null) !== null);
  const rows = held.length === 0 && spec.series.length === 1 ? spec.series : held;
  const deploys = marked(spec).get(bin) ?? [];
  return (
    h.div
      .key("tooltip")
      .attr("aria-hidden", "true")
      .class(
        "pointer-events-none absolute bottom-full z-30 mb-2 flex w-64 max-w-full flex-col gap-1 rounded-[6px] border border-edge bg-canvas px-3 py-2 text-[12px]",
      )
      // Centred on the bin, and held within the plot.
      .style({ left: `clamp(0px, calc(${xOf(bin, spec.bins)}% - 8rem), calc(100% - 16rem))` })
      .children(
        h.span.class("text-muted").children(whenOf(spec, bin)),
        rows.length === 0 && h.span.key("absent").children(absent(spec, bin)),
        rows.slice(0, ROWS).map((series) =>
          h.span
            .key(series.name)
            // A name is never cut short, since its end may be what tells it
            // apart: a long reading goes under it instead.
            .class("flex flex-wrap items-center gap-x-2")
            .children(
              Mark(h, series),
              h.span.class("min-w-0 break-all").children(series.name),
              h.span
                .class("ml-auto pl-2 whitespace-nowrap tabular-nums")
                .children(reading(spec, series, bin)),
            ),
        ),
        rows.length > ROWS &&
          h.span
            .key("more")
            .class("text-muted")
            .children(`and ${rows.length - ROWS} more`),
        deploys.slice(0, ROWS).map((marker, i) =>
          h.span
            .key(`deploy-${i}`)
            .class("break-words text-soft")
            .children(`Deploy: ${deployed(marker)}`),
        ),
        deploys.length > ROWS &&
          h.span
            .key("more-deploys")
            .class("text-muted")
            .children(`and ${deploys.length - ROWS} more deploys`),
      )
  );
};

/**
 * A chart with its reading at `active`, if any. The plot takes focus, and the
 * arrow keys move along it.
 */
export const ChartView = <M>(
  h: Html.H<M>,
  options: {
    spec: ChartSpec;
    active: number | null;
    /** The pointer came over a bin, or left with `null`. */
    onPoint: (bin: number | null) => M;
    onFocus: M;
    /** The plot's, once measured, and what hears of it. */
    width?: number;
    onMeasure?: (width: number) => M;
  },
) => {
  const { spec, onPoint, onFocus, width = NARROW, onMeasure } = options;
  const { bins, compact, stacked, unit } = spec;
  const active = options.active === null ? null : Math.min(options.active, bins - 1);
  const values = spec.series.map((series) => series.values);
  const { top, ticks } = scaleOf(
    Math.max(
      stacked ? highestStack(values) : highestOf(values),
      ...spec.limits.map((l) => l.value),
    ),
    unit,
  );
  const end = spec.start + bins * spec.step;
  const before = (unkept(spec) / Math.max(bins, 1)) * 100;
  const line = (y: number) =>
    h.path.key(`grid-${y}`).attrs({
      d: `M0,${y}H100`,
      stroke: "var(--color-hair)",
      "vector-effect": "non-scaling-stroke",
    });

  const plot = h.div
    .attrs({
      role: "slider",
      tabindex: "0",
      "aria-label": summary(spec),
      "aria-orientation": "horizontal",
      "aria-valuemin": "0",
      "aria-valuemax": String(Math.max(bins - 1, 0)),
      "aria-valuenow": String(active ?? Math.max(bins - 1, 0)),
      "aria-valuetext": readout(spec, active ?? Math.max(bins - 1, 0)),
    })
    .class("relative min-w-0", compact ? "h-10 sm:h-14" : "h-40")
    .on(
      "keydown",
      ({ key, alt, ctrl, meta }) => {
        if (alt || ctrl || meta) return undefined;
        const bin = binForKey(key, active, bins);
        return bin === undefined ? undefined : onPoint(bin);
      },
      { preventDefault: true },
    )
    .on("focus", onFocus)
    .on("blur", onPoint(null))
    .on("pointerleave", onPoint(null))
    .children(
      // Only deploy lines need the width.
      onMeasure !== undefined &&
        spec.markers.length > 0 &&
        h.svg
          .key("measure")
          .attr("aria-hidden", "true")
          .class("pointer-events-none absolute size-0")
          .onMount(MeasurePlot({}).pipe(Mount.map(onMeasure))),
      h.svg
        .key("plot")
        .attrs({ viewBox: "0 0 100 100", preserveAspectRatio: "none", "aria-hidden": "true" })
        .class("absolute inset-0 size-full overflow-visible")
        .children(
          // The bin still filling.
          spec.partial !== null &&
            h.rect.key("partial").attrs({
              x: String((spec.partial / bins) * 100),
              y: "0",
              width: String(100 / bins),
              height: "100",
              fill: "var(--color-edge)",
              // A small chart's bin would otherwise read as a divider.
              "fill-opacity": compact ? "0.35" : "0.6",
            }),
          compact ? line(100) : ticks.map((tick) => line(yOf(tick, top))),
          stacked
            ? barsOf(values, bins, top).map((bar) =>
                h.rect.key(`bar-${bar.bin}-${bar.series}`).attrs({
                  x: String(bar.x),
                  y: String(bar.y),
                  width: String(bar.width),
                  height: String(bar.height),
                  fill: spec.series[bar.series]!.color,
                  "fill-opacity": bar.bin === spec.partial ? "0.55" : "1",
                }),
              )
            : spec.series.map((series) =>
                h.path.key(`line-${series.name}`).attrs({
                  d: linePath(series.values, bins, top),
                  fill: "none",
                  stroke: series.color,
                  "stroke-width": "2",
                  "stroke-linecap": "round",
                  "stroke-linejoin": "round",
                  "stroke-dasharray": DASHES[series.stroke],
                  "vector-effect": "non-scaling-stroke",
                }),
              ),
        ),
      before > 0 &&
        h.span
          .key("unkept")
          .attr("aria-hidden", "true")
          .class(
            "pointer-events-none absolute inset-y-0 left-0 flex items-center justify-center overflow-hidden border-r border-dashed border-muted bg-edge/30 text-[11px] whitespace-nowrap text-muted",
          )
          .style({ width: `${before}%` })
          // A narrow stretch has no room for the words.
          .children(!compact && before >= 20 && "No data"),
      spec.limits.map(({ label, value }) =>
        h.span
          .key(`limit-${label}-${value}`)
          .class(
            "pointer-events-none absolute inset-x-0 border-t-[1.5px] border-dashed border-muted pt-0.5 text-right text-[11px] text-muted",
          )
          .style({ top: `${yOf(value, top)}%` })
          .children(`${label} ${formatValue(unit, value)}`),
      ),
      markerLines(spec, width).map((at) =>
        h.span
          .key(`marker-${at}`)
          .attr("aria-hidden", "true")
          .class("pointer-events-none absolute inset-y-0 border-l border-dashed border-soft/60")
          .style({ left: `${at * 100}%` }),
      ),
      // Over the deploy lines, one of which may well mark the same bin. Not in
      // the plot, which would stretch a circle.
      !stacked &&
        spec.series.flatMap((series) =>
          loneBins(series.values).map((bin) =>
            h.span
              .key(`dot-${series.name}-${bin}`)
              .attr("aria-hidden", "true")
              .class(
                "pointer-events-none absolute size-1.5 -translate-x-1/2 -translate-y-1/2 rounded-full",
              )
              .style({
                left: `${xOf(bin, bins)}%`,
                top: `${yOf(series.values[bin]!, top)}%`,
                backgroundColor: series.color,
              }),
          ),
        ),
      active !== null &&
        h.span
          .key("cursor")
          .class("pointer-events-none absolute inset-y-0 border-l border-muted")
          .style({ left: `${xOf(active, bins)}%` }),
      // The pointer finds its bin in these.
      h.div
        .key("hover")
        .attr("aria-hidden", "true")
        .class("absolute inset-0 flex")
        .children(
          Array.from({ length: bins }, (_, bin) =>
            h.span.key(String(bin)).class("flex-1").on("pointerenter", onPoint(bin)),
          ),
        ),
      active !== null && Tooltip(h, spec, active),
    );

  if (compact) return plot;
  return h.div.class("flex min-w-0 flex-col gap-3").children(
    (spec.series.length > 1 || spec.series.some((series) => series.total !== null)) &&
      Legend(h, spec.series),
    h.div.class("grid grid-cols-[56px_minmax(0,1fr)] gap-x-2 pt-1.5").children(
      h.div
        .key("y")
        .attr("aria-hidden", "true")
        .class("relative h-40 text-right text-[11px] text-muted tabular-nums")
        .children(
          ticks.map((tick) =>
            h.span
              .key(String(tick))
              .class("absolute right-0 -translate-y-1/2 whitespace-nowrap")
              .style({ top: `${yOf(tick, top)}%` })
              .children(formatTick(unit, tick)),
          ),
        ),
      plot,
      h.span.key("corner"),
      h.div
        .key("x")
        .attr("aria-hidden", "true")
        .class("relative h-6 text-[11px] text-muted tabular-nums")
        .children(
          timeTicks(spec.start, end).map(({ time, at, label }, i, ticks) =>
            h.span
              .key(String(time))
              .class(
                "absolute top-2 whitespace-nowrap",
                at < 0.08 ? "" : at > 0.92 ? "-translate-x-full" : "-translate-x-1/2",
                // A phone has room for every other one, the latest among them.
                ticks.length > 3 && (ticks.length - 1 - i) % 2 === 1 && "max-sm:hidden",
              )
              .style({ left: `${at * 100}%` })
              .children(label),
          ),
        ),
    ),
  );
};

// The plot is what holds the element measuring it.
const MeasurePlot = Mount.makeStream(
  "MeasurePlot",
  { args: Schema.Struct({}) },
  (svg: SVGSVGElement, _args, changes) =>
    watchLayout(svg, "[data-none]", changes, (around) => around.clientWidth).pipe(
      Stream.filter((width) => width > 0),
    ),
);

const ChartMessage = UiSchema.TaggedEnum({
  Pointed: { bin: Schema.NullOr(Schema.Number) },
  Focused: {},
  Measured: { width: Schema.Number },
});

/**
 * {@link ChartView}, holding which bin is read. Key it by what it draws.
 */
export const Chart = Html.component({
  name: "Chart",
  props: Schema.Struct({ spec: ChartSpec }),
  model: Schema.Struct({ active: Schema.NullOr(Schema.Number), width: Schema.Number }),
  message: ChartMessage,
}).make({
  init: () => ({ active: null, width: NARROW }),
  update: {
    Pointed: ($, { bin }) => $.evolve({ active: () => bin }),
    // Keyboard focus reads the latest counted bin.
    Focused: ($) =>
      $.evolve({ active: (active) => active ?? counted($.props.spec).at(-1) ?? null }),
    Measured: ($, { width }) => $.evolve({ width: () => width }),
  },
  view: (h, { active, width }) =>
    ChartView(h, {
      width,
      onMeasure: (measured) => ChartMessage.Measured({ width: measured }),
      spec: h.props.spec,
      active,
      onPoint: (bin) => ChartMessage.Pointed({ bin }),
      onFocus: ChartMessage.Focused(),
    }),
});
