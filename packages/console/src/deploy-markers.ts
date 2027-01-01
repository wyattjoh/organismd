// The recorded deploys within the Metrics page's range, on a time line over the
// charts: one marker each, or one with a count for those too close to tell
// apart, listing them under the pointer or keyboard focus.
import * as Schema from "effect/Schema";
import * as Stream from "effect/Stream";
import { Mount, UiSchema } from "effect/ui";
import { Html } from "effect/ui/html";
import { formatTime, timeTicks } from "./chart-geometry.ts";
import { Deploy, DEPLOYS_KEPT } from "./deploys.ts";
import { watchLayout } from "./ui/layout.ts";

// In pixels: how wide a marker is, so how near two can be before they merge,
// and the room a Version under one takes.
const MARKER = 28;
const LABEL = 88;
// A phone's, until the line has been measured.
const NARROW = 300;

/** A Version as short as it still tells apart. */
export const shortVersion = (version: string): string =>
  version.replace(/^sha256:/, "").slice(0, 10);

/** The deploys from `start` to before `end`, oldest first. */
export const deploysWithin = (deploys: readonly Deploy[], start: number, end: number): Deploy[] =>
  deploys.filter(({ time }) => time >= start && time < end).toSorted((a, b) => a.time - b.time);

/**
 * One marker: its deploys, `at` that share of the way along the line, with
 * where its Version fits under it, if it does.
 */
export type Cluster = {
  at: number;
  deploys: Deploy[];
  label: "left" | "center" | "right" | undefined;
};

/**
 * The markers of `deploys`, oldest first, on a line `width` pixels long: each
 * takes in those less than a marker's width after its first, so no two
 * overlap, and a single deploy is labelled only where no neighbour is near.
 */
export const clustersOf = (
  deploys: readonly Deploy[],
  start: number,
  end: number,
  width: number,
): Cluster[] => {
  const x = (time: number) => ((time - start) / (end - start)) * width;
  const held: { x: number; deploys: Deploy[] }[] = [];
  for (const deploy of deploys) {
    const last = held.at(-1);
    if (last !== undefined && x(deploy.time) - last.x < MARKER) last.deploys.push(deploy);
    else held.push({ x: x(deploy.time), deploys: [deploy] });
  }
  return held.map((cluster, i) => {
    const align =
      cluster.x < LABEL / 2 ? "left" : cluster.x > width - LABEL / 2 ? "right" : "center";
    // A label set to one side reaches further towards that neighbour.
    const before = i === 0 ? Infinity : cluster.x - held[i - 1]!.x;
    const after = i === held.length - 1 ? Infinity : held[i + 1]!.x - cluster.x;
    const fits =
      cluster.deploys.length === 1 &&
      before >= (align === "right" ? LABEL * 1.5 : LABEL) &&
      after >= (align === "left" ? LABEL * 1.5 : LABEL);
    return {
      at: cluster.x / width,
      deploys: cluster.deploys,
      label: fits ? align : undefined,
    };
  });
};

const named = ({ version, recovered }: Deploy) =>
  `${shortVersion(version)}${recovered ? " (recovered)" : ""}`;

const describe = ({ deploys }: Cluster) =>
  deploys.length === 1
    ? `Deploy of ${named(deploys[0]!)} at ${formatTime(deploys[0]!.time)}`
    : `${deploys.length} deploys, ${formatTime(deploys[0]!.time)} to ${formatTime(deploys.at(-1)!.time)}: ${deploys.map(named).join(", ")}`;

const Marker = <M>(h: Html.H<M>, cluster: Cluster, i: number) => {
  const { at, deploys, label } = cluster;
  const left = `${at * 100}%`;
  return h.span
    .key(String(i))
    .class("group")
    .children(
      h.button
        .attrs({ type: "button", tabindex: "0", "aria-label": describe(cluster) })
        .class(
          "absolute top-0 flex size-7 -translate-x-1/2 items-center justify-center rounded-full text-[11px] tabular-nums",
        )
        .style({ left })
        .children(
          h.span
            .attr("aria-hidden", "true")
            .class(
              "flex items-center justify-center rounded-full border border-soft bg-canvas group-hover:bg-raised",
              deploys.length === 1 ? "size-2.5" : "h-5 min-w-5 px-1",
            )
            .children(deploys.length > 1 && String(deploys.length)),
        ),
      label !== undefined &&
        h.span
          .key("label")
          .attr("aria-hidden", "true")
          .class(
            "absolute top-7 w-[88px] truncate text-[11px] text-muted",
            label === "center" && "-translate-x-1/2 text-center",
            label === "left" && "-translate-x-3.5",
            label === "right" && "-translate-x-[74px] text-right",
          )
          .style({ left })
          .children(shortVersion(deploys[0]!.version)),
      h.div
        .key("list")
        .attr("aria-hidden", "true")
        .class(
          "absolute top-7 z-30 hidden max-h-64 w-64 max-w-full overflow-y-auto rounded-[6px] border border-edge bg-canvas px-3 py-2 text-[12px] group-focus-within:block group-hover:block",
        )
        // Centred on the marker, and held within the line.
        .style({ left: `clamp(0px, calc(${left} - 8rem), calc(100% - 16rem))` })
        .children(
          h.ul.class("flex flex-col gap-1").children(
            deploys.map((deploy, n) =>
              h.li
                .key(String(n))
                .class("flex flex-wrap justify-between gap-x-2")
                .children(
                  h.span.class("break-all").children(shortVersion(deploy.version)),
                  h.span.class("text-muted tabular-nums").children(formatTime(deploy.time)),
                  deploy.recovered &&
                    h.span
                      .class("w-full text-muted")
                      .children("Recovered: found then, after a restart."),
                ),
            ),
          ),
        ),
    );
};

/**
 * The line for an App's `history`, newest first as it arrives, over `start`
 * to `end`, drawn `width` pixels long.
 */
export const DeployStripView = <M>(
  h: Html.H<M>,
  options: { history: readonly Deploy[]; start: number; end: number; width: number },
) => {
  const { history, start, end, width } = options;
  const deploys = deploysWithin(history, start, end);
  const oldest = history.at(-1)?.time;
  // A full history has let older deploys go.
  const cut = history.length >= DEPLOYS_KEPT && oldest !== undefined && oldest > start;
  return h.div.class("flex flex-col gap-2").children(
    cut &&
      h.p
        .key("cut")
        .class("text-[12px] text-muted")
        .children(
          `Only the last ${DEPLOYS_KEPT} deploys are kept. Any before ${formatTime(oldest)} aren't marked.`,
        ),
    deploys.length === 0
      ? h.p.key("none").class("text-[12px] text-muted").children("No deploys marked in this range.")
      : h.div
          .key("line")
          .class("px-3.5")
          .children(
            h.div.class("relative h-12").children(
              h.span
                .key("axis")
                .attr("aria-hidden", "true")
                .class("absolute inset-x-0 top-3.5 border-t border-hair"),
              clustersOf(deploys, start, end, width).map((cluster, i) => Marker(h, cluster, i)),
            ),
            h.div
              .attr("aria-hidden", "true")
              .class("relative h-4 text-[11px] text-muted tabular-nums")
              .children(
                timeTicks(start, end, width < 500 ? 4 : 7).map(({ time, at, label }) =>
                  h.span
                    .key(String(time))
                    .class(
                      "absolute whitespace-nowrap",
                      at < 0.08 ? "" : at > 0.92 ? "-translate-x-full" : "-translate-x-1/2",
                    )
                    .style({ left: `${at * 100}%` })
                    .children(label),
                ),
              ),
          ),
  );
};

// The line is as wide as what holds this, less the marker it is inset by.
const MeasureLine = Mount.makeStream(
  "MeasureLine",
  { args: Schema.Struct({}) },
  (svg: SVGSVGElement, _args, changes) =>
    watchLayout(svg, "[data-none]", changes, (around) => around.clientWidth - MARKER).pipe(
      Stream.filter((width) => width > 0),
    ),
);

const StripMessage = UiSchema.TaggedEnum({ MeasuredLine: { width: Schema.Number } });

/** {@link DeployStripView}, measuring the width it has. */
export const DeployStrip = Html.component({
  name: "DeployStrip",
  props: Schema.Struct({
    history: Schema.Array(Deploy),
    start: Schema.Number,
    end: Schema.Number,
  }),
  model: Schema.Struct({ width: Schema.Number }),
  message: StripMessage,
}).make({
  init: () => ({ width: NARROW }),
  update: { MeasuredLine: ($, { width }) => $.evolve({ width: () => width }) },
  view: (h, { width }) =>
    h.div.children(
      h.svg
        .key("measure")
        .attr("aria-hidden", "true")
        .class("block h-0 w-full")
        .onMount(
          MeasureLine({}).pipe(
            Mount.map((measured) => StripMessage.MeasuredLine({ width: measured })),
          ),
        ),
      DeployStripView(h, { ...h.props, width }),
    ),
});
