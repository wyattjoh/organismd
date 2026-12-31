// The App's committed config as a Cloudflare-style strip over the App
// detail's Overview: what invokes the App on the left, its Fleet in the
// middle, and on the right its bindings, or for a multi-Worker App one card
// per Worker holding that Worker's own triggers and bindings, wired with
// measured SVG elbows, and queue brackets between Worker cards.
import * as Schema from "effect/Schema";
import { Mount, UiSchema, type View } from "effect/ui";
import { Html } from "effect/ui/html";
import { RESERVED_PREFIX, type AppConfig, type WorkerConfig } from "./config.ts";
import { configNotice, ConfigState, workersIn } from "./data.ts";
import { bytes, duration, version } from "./format.ts";
import { appHealth, AppStatus, readyInstances, type WorkerRole } from "./status.ts";
import { CopyValue } from "./ui/copy.ts";
import { Glyph, type GlyphId } from "./ui/glyph.ts";
import { Icon } from "./ui/icon.ts";
import { watchLayout } from "./ui/layout.ts";
import { ConvergedTag, HEALTH, INSTANCE_HEALTH, StatusDot, Tag } from "./ui/ui.ts";

/**
 * The visual kind of a binding; Worker sections link to other Workers.
 */
type Kind = "worker" | "d1" | "r2" | "kv" | "queue" | "do" | "assets" | "env";

/**
 * The glyph each binding kind draws; a Worker's bindings reach other Workers.
 */
const KIND_GLYPH = {
  worker: "service",
  d1: "d1",
  r2: "r2",
  kv: "kv",
  queue: "queue",
  do: "do",
  assets: "assets",
  env: "env",
} satisfies Record<Kind, GlyphId>;

type Row = { name: string; target: string; note?: string | undefined };
type Section = { kind: Kind; label: string; rows: Row[] };

// A KV, D1, R2 or Queue producer binding's row: its name and the resource it names.
const resourceRows = (bindings: AppConfig["kv"]): Row[] =>
  bindings.map((b) => ({ name: b.binding, target: b.resource }));

/**
 * Groups public resource and environment bindings, omitting empty sections.
 *
 * @param config - A Worker's redacted committed config.
 * @returns Binding sections in display order.
 */
const sectionsOf = (config: AppConfig): Section[] => {
  const sections: Section[] = [
    { kind: "d1", label: "D1 database", rows: resourceRows(config.d1) },
    { kind: "r2", label: "R2 bucket", rows: resourceRows(config.r2) },
    { kind: "kv", label: "KV namespace", rows: resourceRows(config.kv) },
    { kind: "queue", label: "Queue producer", rows: resourceRows(config.producers) },
    {
      kind: "do",
      label: "Durable Object",
      rows: config.durableObjects.map(({ name, class_name }) => ({ name, target: class_name })),
    },
    {
      kind: "assets",
      label: "Assets",
      rows: config.assets ? [{ name: config.assets.binding, target: "static assets" }] : [],
    },
    {
      kind: "env",
      label: "Environment",
      rows: [
        ...config.vars.map((name) => ({ name, target: "var" })),
        ...config.json.map((name) => ({ name, target: "JSON" })),
        ...config.secrets.map((name) => ({ name, target: "brokered secret" })),
      ],
    },
  ];
  return sections.filter((section) => section.rows.length > 0);
};

const bindingCount = (sections: Section[]) => sections.reduce((n, s) => n + s.rows.length, 0);
const triggerCount = (triggers: TriggerSection[]) =>
  triggers.reduce((n, t) => n + t.rows.length, 0);

/**
 * Display labels for each Worker's role in the App's Commit.
 */
const ROLE_LABEL = {
  primary: "Primary Worker",
  member: "Member Worker",
  router: "Router",
} satisfies Record<WorkerRole, string>;

// Requests reach the router first, then the primary Worker, and the other members
// only through them; the cards read in that order.
const ROLE_ORDER = { router: 0, primary: 1, member: 2 } satisfies Record<WorkerRole, number>;

/**
 * Identifies generated router infrastructure by its committed role.
 *
 * @param worker - A Worker or card carrying its role.
 * @returns Whether it is the App's router.
 */
const isRouter = ({ role }: { role: WorkerRole }) => role === "router";

// The wire key of a Worker's card. Script names are unique within a Commit,
// so edges between Workers can name their ends by script.
const workerWire = (script: string) => `worker:${script}`;

type Trigger = { glyph: GlyphId; name: string; note: string | undefined };
type TriggerSection = { label: string; rows: Trigger[] };

// One Worker of a multi-Worker App as its card draws it.
type WorkerCard = {
  wire: string;
  role: WorkerRole;
  script: string;
  triggers: TriggerSection[];
  sections: Section[];
};

/**
 * An asynchronous producer-to-consumer queue path between App Workers.
 */
type QueueEdge = { from: string; to: string; queue: string };

/**
 * Finds producer-to-consumer pairs on different Workers sharing a queue.
 *
 * @param workers - The App's committed Workers in deploy order.
 * @returns Queue edges in producer order.
 */
const queueEdgesOf = (workers: readonly WorkerConfig[]): QueueEdge[] =>
  workers.flatMap((producer) =>
    producer.config.producers.flatMap(({ resource: queue }) =>
      workers
        .filter(
          (consumer) =>
            consumer.script !== producer.script &&
            consumer.config.consumers.some((c) => c.queue === queue),
        )
        .map((consumer) => ({ from: producer.script, to: consumer.script, queue })),
    ),
  );

const joinNotes = (notes: (string | undefined)[]) =>
  notes.filter((note) => note !== undefined).join(" · ") || undefined;

// What invokes one Worker: the crons its own config declares and the queues
// it consumes, each naming the Workers producing onto it (none for a
// single-Worker App). The router's crons combine every Worker's, each
// already drawn on the Worker declaring it.
const triggersOf = (worker: WorkerConfig, edges: readonly QueueEdge[]) => ({
  crons: (isRouter(worker) ? [] : worker.config.crons).map((name): Trigger => ({
    glyph: "cron",
    name,
    note: undefined,
  })),
  queues: worker.config.consumers.map((consumer): Trigger => {
    const producers = edges
      .filter((edge) => edge.to === worker.script && edge.queue === consumer.queue)
      .map((edge) => edge.from);
    return {
      glyph: "queue",
      name: consumer.queue,
      note: joinNotes([
        producers.length > 0 ? `from ${producers.join(", ")}` : undefined,
        consumer.dead_letter_queue && `dead letters → ${consumer.dead_letter_queue}`,
      ]),
    };
  }),
});

// A Worker card's trigger sections, leaving out those it has none of.
const workerTriggersOf = (worker: WorkerConfig, edges: readonly QueueEdge[]): TriggerSection[] => {
  const { crons, queues } = triggersOf(worker, edges);
  return [
    { label: "Crons", rows: crons },
    { label: "Queue consumer", rows: queues },
  ].filter((section) => section.rows.length > 0);
};

// The router's binding to the primary Worker or a Worker Service's Worker.
const WORKER_SERVICE_PREFIX = `${RESERVED_PREFIX}WORKER_`;

/**
 * A synchronous service path, retaining unresolved targets and entrypoints.
 */
type ServiceEdge = {
  from: string;
  to: WorkerConfig | undefined;
  workerService: boolean;
  binding: string;
  service: string;
  entrypoint: string | undefined;
};

/**
 * Resolves public service bindings and router Worker Services by script,
 * retaining unknown targets and omitting other reserved bindings.
 *
 * @param app - The App's name, also resolving its primary Worker.
 * @param workers - The App's committed Workers in deploy order.
 * @returns Service edges in deploy order.
 */
const serviceEdgesOf = (app: string, workers: readonly WorkerConfig[]): ServiceEdge[] => {
  const resolve = (service: string) =>
    workers.find((w) => !isRouter(w) && w.script === service) ??
    workers.find((w) => w.role === "primary" && service === app);
  return workers.flatMap((worker) => {
    const workerService = isRouter(worker);
    return worker.config.services
      .filter(({ binding }) =>
        workerService
          ? binding.startsWith(WORKER_SERVICE_PREFIX)
          : !binding.startsWith(RESERVED_PREFIX),
      )
      .map(({ binding, service, entrypoint }) => ({
        from: worker.script,
        to: resolve(service),
        workerService,
        binding,
        service,
        entrypoint,
      }));
  });
};

/**
 * Visible explanation for a service target absent from the Commit.
 */
const UNRESOLVED = "no such Worker";

/**
 * Labels a router target as the primary Worker or a Worker Service.
 *
 * @param to - The resolved target, if present.
 * @returns The router binding's public label.
 */
const workerServiceName = (to: WorkerConfig | undefined) =>
  to?.role === "primary" ? ROLE_LABEL.primary : "Worker Service";

// A Worker's service bindings, or the router's Worker Services, as a section
// of rows naming the Worker each reaches.
const serviceSectionOf = (worker: WorkerConfig, edges: readonly ServiceEdge[]): Section => {
  const own = edges.filter((edge) => edge.from === worker.script);
  if (isRouter(worker)) {
    return {
      kind: "worker",
      label: "Worker Services",
      rows: own.map(({ to, service }) => ({
        name: workerServiceName(to),
        target: to?.script ?? service,
        note: to ? undefined : UNRESOLVED,
      })),
    };
  }
  return {
    kind: "worker",
    label: "Service binding",
    rows: own.map(({ to, binding, service, entrypoint }) => ({
      name: binding,
      target: to?.script ?? service,
      note: joinNotes([entrypoint && `entrypoint ${entrypoint}`, to ? undefined : UNRESOLVED]),
    })),
  };
};

// A Worker's bindings, its queue producers naming the Workers consuming them,
// then its service bindings to the App's Workers.
const workerSectionsOf = (
  worker: WorkerConfig,
  edges: readonly QueueEdge[],
  services: readonly ServiceEdge[],
): Section[] =>
  [
    ...sectionsOf(worker.config).map((section) => {
      if (section.kind !== "queue") return section;
      return {
        ...section,
        rows: section.rows.map((row) => {
          const consumers = edges
            .filter((edge) => edge.from === worker.script && edge.queue === row.target)
            .map((edge) => edge.to);
          return consumers.length > 0 ? { ...row, note: `to ${consumers.join(", ")}` } : row;
        }),
      };
    }),
    serviceSectionOf(worker, services),
  ].filter((section) => section.rows.length > 0);

const workerCardsOf = (
  workers: readonly WorkerConfig[],
  edges: readonly QueueEdge[],
  services: readonly ServiceEdge[],
): WorkerCard[] =>
  workers
    .map((worker) => ({
      wire: workerWire(worker.script),
      role: worker.role,
      script: worker.script,
      triggers: workerTriggersOf(worker, edges),
      sections: workerSectionsOf(worker, edges, services),
    }))
    .sort((a, b) => ROLE_ORDER[a.role] - ROLE_ORDER[b.role]);

// An elbow from (x1, y1) to (x2, y2) turning at the gap's midpoint.
const elbow = (x1: number, y1: number, x2: number, y2: number) => {
  const mx = (x1 + x2) / 2;
  const r = Math.min(8, Math.abs(y2 - y1) / 2);
  if (r < 1) return `M ${x1} ${y1} H ${x2}`;
  const dir = Math.sign(y2 - y1);
  return `M ${x1} ${y1} H ${mx - r} Q ${mx} ${y1} ${mx} ${y1 + dir * r} V ${y2 - dir * r} Q ${mx} ${y2} ${mx + r} ${y2} H ${x2}`;
};

// A bracket out of the right of (x, y1), `out` wide, back into (x, y2): an
// edge between two cards stacked in one column.
const bracket = (x: number, y1: number, y2: number, out: number) => {
  const xo = x + out;
  const r = Math.min(8, Math.abs(y2 - y1) / 2, out / 2);
  const dir = Math.sign(y2 - y1) || 1;
  return `M ${x} ${y1} H ${xo - r} Q ${xo} ${y1} ${xo} ${y1 + dir * r} V ${y2 - dir * r} Q ${xo} ${y2} ${xo - r} ${y2} H ${x + 3}`;
};

// An edge between two cards, by their wire keys.
const Edge = Schema.Struct({ from: Schema.String, to: Schema.String });

/**
 * Decoded type of an edge between two cards.
 */
type Edge = typeof Edge.Type;

// An edge between two cards of one column, labelled beside its bracket. One
// with no `to` reaches no card, and ends in a stub out of `from`.
const Loop = Schema.Struct({
  from: Schema.String,
  to: Schema.NullOr(Schema.String),
  label: Schema.String,
});
type Loop = typeof Loop.Type;

const WirePath = Schema.Struct({
  d: Schema.String,
  label: Schema.NullOr(Schema.Struct({ text: Schema.String, x: Schema.Number, y: Schema.Number })),
});
type WirePath = typeof WirePath.Type;

const WiresProps = Schema.Struct({ edges: Schema.Array(Edge), loops: Schema.Array(Loop) });

// How far each successive bracket reaches past the column.
const LOOP_OUT = 18;
const LOOP_STEP = 16;

const measureWires = (around: Element, { edges, loops }: typeof WiresProps.Type): WirePath[] => {
  const base = around.getBoundingClientRect();
  const at = (key: string) =>
    around.querySelector(`[data-wire="${CSS.escape(key)}"]`)?.getBoundingClientRect();
  const elbows = edges.flatMap(({ from, to }): WirePath[] => {
    const a = at(from);
    const b = at(to);
    if (!a || !b) return [];
    return [
      {
        d: elbow(
          a.right - base.left,
          a.top + a.height / 2 - base.top,
          b.left - base.left - 3,
          b.top + b.height / 2 - base.top,
        ),
        label: null,
      },
    ];
  });
  const brackets = loops.flatMap(({ from, to, label }, i): WirePath[] => {
    const a = at(from);
    if (!a) return [];
    const out = LOOP_OUT + i * LOOP_STEP;
    const y1 = a.top + a.height / 2 - base.top;
    if (to === null) {
      const x = a.right - base.left;
      return [{ d: `M ${x} ${y1} H ${x + out}`, label: { text: label, x: x + out + 4, y: y1 } }];
    }
    const b = at(to);
    if (!b) return [];
    const x = Math.max(a.right, b.right) - base.left;
    const y2 = b.top + b.height / 2 - base.top;
    return [
      { d: bracket(x, y1, y2, out), label: { text: label, x: x + out + 4, y: (y1 + y2) / 2 } },
    ];
  });
  return [...elbows, ...brackets];
};

const MeasureWires = Mount.makeStream(
  "MeasureWires",
  { args: WiresProps },
  (svg: SVGSVGElement, _args, changes) => watchLayout(svg, "[data-wire]", changes, measureWires),
);

const WiresMessage = UiSchema.TaggedEnum({ MeasuredWires: { paths: Schema.Array(WirePath) } });

/**
 * Draws measured edges between the cards `data-wire` names, and labelled
 * loops between cards of one column, following renders and resizes. A
 * decorative SVG overlay: the cards carry the accessible text.
 */
const Wires = Html.component({
  name: "Wires",
  props: WiresProps,
  model: Schema.Struct({ paths: Schema.Array(WirePath) }),
  message: WiresMessage,
}).make({
  init: () => ({ paths: [] }),
  update: { MeasuredWires: ($, { paths }) => $.evolve({ paths: () => paths }) },
  view: (h, { paths }) => {
    const marker = h.id("arrow");
    return h.svg
      .attr("aria-hidden", "true")
      .class("pointer-events-none absolute inset-0 size-full overflow-visible")
      .onMount(
        MeasureWires(h.props).pipe(Mount.map((paths) => WiresMessage.MeasuredWires({ paths }))),
      )
      .children(
        h.defs(
          h.marker
            .id(marker)
            .attrs({
              viewBox: "0 0 8 8",
              refX: "6",
              refY: "4",
              markerWidth: "8",
              markerHeight: "8",
              orient: "auto",
            })
            .children(
              h.path.attrs({
                d: "M1 1 L6 4 L1 7",
                fill: "none",
                stroke: "var(--color-muted)",
                "stroke-width": "1.5",
              }),
            ),
        ),
        paths.map(({ d, label }) =>
          h.g(
            h.path.attrs({
              d,
              fill: "none",
              stroke: "var(--color-muted)",
              "stroke-width": "1.5",
              "marker-end": `url(#${marker})`,
            }),
            label &&
              h.svgText
                .attrs({
                  x: String(label.x),
                  y: String(label.y),
                  transform: `rotate(90 ${label.x} ${label.y})`,
                  "text-anchor": "middle",
                })
                .class("fill-muted font-mono text-[11px]")
                .children(label.text),
          ),
        ),
      );
  },
});

/**
 * Shared card frame with a hairline border.
 */
const CARD = "rounded-[12px] border border-hair bg-panel";

/**
 * A bindings panel: its header and row count, then its content. With a
 * `toggle` message the header is a disclosure button.
 *
 * @param h - The view's builders.
 * @param options - Header, wire key, disclosure state and content.
 * @returns The bindings panel.
 */
const Panel = <M, H extends View.Children<M>, C extends View.Input<M, any>>(
  h: Html.H<M>,
  options: {
    wire: string;
    header: H;
    count: number;
    toggle?: { open: boolean; message: M } | undefined;
    children: C;
  },
) => {
  const { wire, count, toggle } = options;
  const layout = "flex h-12 shrink-0 items-center gap-2 px-4 text-[14px] font-medium text-ink";
  const open = toggle?.open ?? true;
  return h.div.class(CARD, "flex flex-col overflow-hidden").children(
    toggle
      ? h.button
          .attrs({ type: "button", "data-wire": wire, "aria-expanded": open ? "true" : "false" })
          .on("click", toggle.message)
          .class(layout, "cursor-pointer transition-colors hover:bg-raised")
          .children(
            options.header,
            Tag(h, "neutral").children(String(count)),
            Icon(h, "chevron").class(
              "ml-auto size-4 text-muted transition-transform duration-200",
              open && "rotate-180",
            ),
          )
      : h.div
          .attr("data-wire", wire)
          .class(layout)
          .children(options.header, Tag(h, "neutral").children(String(count))),
    open && h.div.class("flex flex-col border-t border-hair").children(options.children),
  );
};

/**
 * A shared empty-state or unavailable-config message.
 *
 * @param h - The view's builders.
 * @param text - The message to display.
 * @returns Muted panel content.
 */
const Empty = <M>(h: Html.H<M>, text: string) =>
  h.p.class("px-4 py-3 text-[13px] text-muted").children(text);

const TriggerRow = <M>(h: Html.H<M>, { glyph, name, note }: Trigger) =>
  h.div
    .class("flex flex-col gap-0.5 px-4 py-2.5 font-mono text-[12px]")
    .children(
      h.span
        .class("flex items-center gap-2 text-ink")
        .children(Glyph(h, glyph, "size-4"), h.span.class("truncate").children(name)),
      note !== undefined && h.span.class("truncate pl-5.5 text-muted").children(note),
    );

const BindingRows = <M>(h: Html.H<M>, section: Section) =>
  h.div.class("flex flex-col gap-2 px-4 py-3").children(
    h.span.class("text-[13px] text-muted").children(section.label),
    section.rows.map((row) =>
      h.div
        .class("flex flex-col gap-0.5 font-mono text-[12px]")
        .children(
          h.div
            .class("grid grid-cols-[minmax(0,1fr)_auto_minmax(0,1fr)] items-center gap-3")
            .children(
              h.span.class("truncate text-ink").children(row.name),
              Icon(h, "arrow-right").class("size-3.5 text-muted"),
              h.span
                .class("flex min-w-0 items-center gap-1.5 text-muted")
                .children(
                  Glyph(h, KIND_GLYPH[section.kind], "size-4"),
                  h.span.class("truncate").children(row.target),
                ),
            ),
          row.note !== undefined &&
            h.span.class("truncate text-right text-muted").children(row.note),
        ),
    ),
  );

/**
 * One labelled fact of a card, its value at the end of a hairline.
 */
const Fact = <M, C extends View.Input<M, any>>(h: Html.H<M>, label: string, value: C) =>
  h.div
    .class("flex items-center gap-3 text-[13px]")
    .children(
      h.span.class("shrink-0 text-muted").children(label),
      h.span.class("h-px flex-1 bg-hair"),
      value,
    );

/**
 * A fact's value, or any short code, in a card.
 */
const Code = <M>(h: Html.H<M>, text: string) =>
  h.span.class("font-mono text-[12px] break-all text-ink").children(text);

/**
 * The App's Version, cut short beside its label: hovering shows it whole and
 * a click copies it.
 *
 * @param h - The view's builders.
 * @param app - The App's status.
 * @returns The labelled Version.
 */
export const VersionFact = <M>(h: Html.H<M>, app: AppStatus) =>
  Fact(
    h,
    "Version",
    app.version === null
      ? Code(h, version(app.version))
      : CopyValue(h, { key: "version", props: { text: app.version, label: "Version" } }),
  );

/**
 * The App's shared Fleet: deployment facts and Instance health rows.
 *
 * @param h - The view's builders.
 * @param app - The App's status.
 * @param label - The Fleet's display label.
 * @returns The Fleet card used by both graph layouts.
 */
const FleetCard = <M>(h: Html.H<M>, app: AppStatus, label: string) => {
  const total = app.instances.length;
  return h.div.class(CARD, "flex w-[300px] shrink-0 flex-col overflow-hidden").children(
    h.div
      .attr("data-wire", "worker")
      .class("flex h-12 shrink-0 items-center gap-2 px-4")
      .children(
        Glyph(h, "fleet"),
        h.span.class("text-[14px] font-medium text-ink").children(label),
        Tag(h, "neutral").children(`${total} ${total === 1 ? "Instance" : "Instances"}`),
        h.span.class("ml-auto").children(StatusDot(h, HEALTH[appHealth(app)].tone)),
      ),
    h.div.class("flex flex-col divide-y divide-hair border-t border-hair").children(
      h.div
        .class("flex flex-col gap-2.5 px-4 py-3")
        .children(
          h.span.class("text-[13px] text-muted").children("Deployment"),
          VersionFact(h, app),
          Fact(h, "Converged", ConvergedTag(h, app.converged)),
        ),
      h.div.class("flex flex-col gap-2 px-4 py-3").children(
        h.span
          .class("text-[13px] text-muted")
          .children(`Instances · ${readyInstances(app)}/${total} ready`),
        total === 0 && h.span.class("text-[13px] text-muted").children("None"),
        app.instances.map((instance) => {
          const health = INSTANCE_HEALTH[instance.health];
          return h.div
            .class("flex items-center gap-2.5 font-mono text-[12px]")
            .children(
              StatusDot(h, health.tone),
              h.span.class("truncate text-ink").children(instance.name),
              h.span
                .class("ml-auto shrink-0 text-muted")
                .children(
                  instance.ready
                    ? `${duration(instance.uptimeSeconds)} · ${bytes(instance.cgroup?.memoryCurrentBytes)}`
                    : health.label,
                ),
            );
        }),
      ),
    ),
  );
};

const BindingSections = <M>(
  h: Html.H<M>,
  triggers: readonly TriggerSection[],
  sections: readonly Section[],
) =>
  h.div.class("flex flex-col divide-y divide-hair").children(
    triggers.map((trigger) =>
      h.div.class("flex flex-col py-1").children(
        h.span.class("px-4 pt-2 text-[13px] text-muted").children(trigger.label),
        trigger.rows.map((row) => TriggerRow(h, row)),
      ),
    ),
    sections.map((section) => BindingRows(h, section)),
  );

// One Worker of a multi-Worker App, with its own bindings. The router is the
// generated infrastructure in front of the App's own Workers.
const WorkerPanel = <M>(h: Html.H<M>, card: WorkerCard, toggle: { open: boolean; message: M }) =>
  h.section.attr("aria-label", `Worker ${card.script}`).children(
    Panel(h, {
      wire: card.wire,
      header: [
        Glyph(h, "worker"),
        h.span.class("truncate font-mono text-[13px]").children(card.script),
        h.span.class("shrink-0 text-[13px] font-normal text-muted").children(ROLE_LABEL[card.role]),
        isRouter(card) && Tag(h, "neutral").children("Infrastructure"),
      ],
      count: triggerCount(card.triggers) + bindingCount(card.sections),
      toggle,
      children:
        card.triggers.length + card.sections.length > 0
          ? BindingSections(h, card.triggers, card.sections)
          : Empty(h, "No bindings"),
    }),
  );

const BindingsStripMessage = UiSchema.TaggedEnum({ ToggledPanel: { key: Schema.String } });

// Triggers start collapsed, bindings and Worker cards open.
const isOpen = (open: Readonly<Record<string, boolean>>, key: string) =>
  open[key] ?? (key === "bindings" || key.startsWith("worker:"));

/**
 * The App's triggers, Fleet and bindings as one wired strip: a single-Worker
 * App's bindings in one panel, a multi-Worker App's in one card per Worker.
 */
export const BindingsStrip = Html.component({
  name: "BindingsStrip",
  props: Schema.Struct({ app: AppStatus, config: ConfigState }),
  model: Schema.Struct({ open: Schema.Record(Schema.String, Schema.Boolean) }),
  message: BindingsStripMessage,
}).make({
  init: () => ({ open: {} }),
  update: {
    ToggledPanel: ($, { key }) => ({
      open: { ...$.model.open, [key]: !isOpen($.model.open, key) },
    }),
  },
  view: (h, model) => {
    const { app, config } = h.props;
    const workers = workersIn(config);
    const toggle = (key: string) => ({
      open: isOpen(model.open, key),
      message: BindingsStripMessage.ToggledPanel({ key }),
    });

    // A multi-Worker App draws each Worker as its own card, holding its own
    // triggers; a single-Worker App keeps one Bindings panel, as the Fleet card
    // is its Worker, and its triggers in a column of their own.
    const multi = workers.length > 1;
    const queueEdges = multi ? queueEdgesOf(workers) : [];
    const serviceEdges = multi ? serviceEdgesOf(app.name, workers) : [];
    const cards = multi ? workerCardsOf(workers, queueEdges, serviceEdges) : undefined;
    const loops: Loop[] = [
      ...queueEdges.map(({ from, to, queue }) => ({
        from: workerWire(from),
        to: workerWire(to),
        label: queue,
      })),
      ...serviceEdges.map(({ from, to, workerService, binding, entrypoint }) => ({
        from: workerWire(from),
        to: to ? workerWire(to.script) : null,
        label: workerService
          ? workerServiceName(to)
          : [binding, entrypoint].filter(Boolean).join(" · "),
      })),
    ];
    // Requests reach a routed App's router, else its primary Worker; every
    // other Worker only through the edges between them. The cards read in
    // that order, so the first is the one requests reach.
    const entry = cards?.[0] ?? { wire: "bindings" };
    const single = multi ? undefined : workers.at(0);
    const sections = single ? sectionsOf(single.config) : [];
    const singleTriggers = single ? triggersOf(single, []) : { crons: [], queues: [] };
    const triggers = cards
      ? []
      : [
          { key: "crons", label: "Crons", rows: singleTriggers.crons },
          { key: "queues", label: "Queues", rows: singleTriggers.queues },
        ];
    const edges = [
      ...triggers.map(({ key }) => ({ from: key, to: "worker" })),
      { from: "worker", to: entry.wire },
    ];
    const notice = configNotice(config, CONFIG_WORDING);

    return h.div.class("dish-grid overflow-x-auto rounded-[12px] border border-hair p-6").children(
      h.div
        // Room on the right for the brackets between Worker cards and their labels.
        .style({ paddingRight: loops.length > 0 && `${LOOP_OUT + loops.length * LOOP_STEP}px` })
        .class("relative mx-auto flex w-max items-start gap-[72px]")
        .children(
          Wires(h, { props: { edges, loops } }),
          triggers.length > 0 &&
            h.div.class("flex w-[260px] shrink-0 flex-col gap-3").children(
              triggers.map(({ key, label, rows }) =>
                Panel(h, {
                  wire: key,
                  header: [label],
                  count: rows.length,
                  toggle: toggle(key),
                  children:
                    rows.length > 0 ? rows.map((row) => TriggerRow(h, row)) : Empty(h, "None"),
                }),
              ),
            ),
          FleetCard(h, app, cards ? "Fleet" : "Worker"),
          h.div.class("flex w-[340px] shrink-0 flex-col gap-3").children(
            notice &&
              Panel(h, {
                wire: "bindings",
                header: ["Bindings"],
                count: 0,
                children: Empty(h, notice.text),
              }),
            !notice && cards?.map((card) => WorkerPanel(h, card, toggle(card.wire))),
            !notice &&
              !cards &&
              Panel(h, {
                wire: "bindings",
                header: ["Bindings"],
                count: bindingCount(sections),
                toggle: toggle("bindings"),
                children: BindingSections(h, [], sections),
              }),
          ),
        ),
    );
  },
});

/**
 * How a graph words the config it can't draw.
 */
const CONFIG_WORDING = {
  loading: "Loading config…",
  failed: "Couldn't read config",
  none: "No Version committed, so there are no bindings to show.",
};

// Shared graph primitives for the Worker overview.
export {
  CARD,
  Code,
  CONFIG_WORDING,
  Empty,
  Fact,
  isRouter,
  KIND_GLYPH,
  Panel,
  queueEdgesOf,
  ROLE_LABEL,
  sectionsOf,
  serviceEdgesOf,
  UNRESOLVED,
  Wires,
  workerServiceName,
};
export type { Edge, Kind, QueueEdge, ServiceEdge };
