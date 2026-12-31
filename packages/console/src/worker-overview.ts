// An App as a graph, read left to right: its entry points, the Workers they
// reach, and the selected Worker's bindings, grouped by kind. A Worker reached
// only from another one joins the graph, after it, while it is selected.
import type { View } from "effect/ui";
import type { Html } from "effect/ui/html";
import {
  CARD,
  Code,
  CONFIG_WORDING,
  Empty,
  Fact,
  KIND_GLYPH,
  Panel,
  queueEdgesOf,
  sectionsOf,
  serviceEdgesOf,
  UNRESOLVED,
  Wires,
  type Edge,
  type Kind,
  type QueueEdge,
  type ServiceEdge,
} from "./bindings-strip.ts";
import type { WorkerConfig } from "./config.ts";
import { configNotice, workersIn, type ConfigState } from "./data.ts";
import type { AppStatus } from "./status.ts";
import { Glyph, type GlyphId } from "./ui/glyph.ts";
import { Icon } from "./ui/icon.ts";
import { Tag } from "./ui/ui.ts";
import { focusedWorker, inOrder, shortName } from "./worker-picker.ts";

/**
 * Snapshot data and the Worker the URL selects for the App overview.
 */
export type WorkerOverviewOptions<M> = {
  app: AppStatus;
  config: ConfigState;
  worker: string | undefined;
  onSelectWorker: (script: string | undefined) => M;
};

// A row naming another Worker, which focuses it when clicked.
type Ref = { script: string; label: string };

// A row reached from, or reaching, another Worker: `via.text` then its link.
type Via = { text: string; ref: Ref };

type OutRow = {
  name: string;
  target: string;
  note?: string | undefined;
  ref?: Ref | undefined;
  via?: Via | undefined;
};
type Output = { key: string; kind: Kind; label: string; rows: OutRow[] };

type Select<M> = (script: string) => M;

const RefLink = <M>(h: Html.H<M>, target: Ref, onSelect: Select<M>) =>
  h.button
    .attrs({ type: "button", title: target.script })
    .on("click", onSelect(target.script))
    .class(
      "cursor-pointer truncate rounded-[4px] text-soft underline decoration-edge underline-offset-4 hover:decoration-current",
    )
    .children(target.label);

const ViaLine = <M>(h: Html.H<M>, via: Via, onSelect: Select<M>) =>
  h.span
    .class("flex min-w-0 items-center gap-1.5 text-muted")
    .children(h.span.class("shrink-0").children(via.text), RefLink(h, via.ref, onSelect));

// The header of a binding's card, which its wire meets.
const CardHeader = <M>(
  h: Html.H<M>,
  { wire, glyph, label, count }: { wire: string; glyph: GlyphId; label: string; count: number },
) =>
  h.div
    .attr("data-wire", wire)
    .class("flex h-10 shrink-0 items-center gap-2 px-4 text-[13px] font-medium text-ink")
    .children(Glyph(h, glyph), label, Tag(h, "neutral").class("ml-auto").children(String(count)));

// Text cut to the room it has, whole on hover.
const Cut = <M>(h: Html.H<M>, text: string) =>
  h.span.attr("title", text).class("truncate").children(text);

const OutputCard = <M>(h: Html.H<M>, output: Output, onSelect: Select<M>) =>
  h.section
    .attr("aria-label", output.label)
    .class(CARD, "flex flex-col overflow-hidden")
    .children(
      CardHeader(h, {
        wire: output.key,
        glyph: KIND_GLYPH[output.kind],
        label: output.label,
        count: output.rows.length,
      }),
      h.div
        .class("flex flex-col gap-2 border-t border-hair px-4 py-3")
        .children(
          output.rows.map((row) =>
            h.div
              .class("flex flex-col gap-0.5 font-mono text-[12px]")
              .children(
                h.div
                  .class("grid grid-cols-[minmax(0,1fr)_auto_minmax(0,1.3fr)] items-center gap-3")
                  .children(
                    Cut(h, row.name).class("text-ink"),
                    Icon(h, "arrow-right").class("size-3.5 text-muted"),
                    h.span
                      .class("flex min-w-0 items-center justify-end text-muted")
                      .children(row.ref ? RefLink(h, row.ref, onSelect) : Cut(h, row.target)),
                  ),
                row.via && h.span.class("flex justify-end").children(ViaLine(h, row.via, onSelect)),
                row.note !== undefined && Cut(h, row.note).class("text-right text-muted"),
              ),
          ),
        ),
    );

// A fact of a Worker's card: cut to one line, whole on hover.
type WorkerFact = { label: string; value: string };

/**
 * What reaches a Worker from within its App, always shown on its card: the
 * Workers calling it and the queues it consumes.
 */
const triggersOf = (
  worker: WorkerConfig,
  queues: readonly QueueEdge[],
  services: readonly ServiceEdge[],
  label: (script: string) => string,
): WorkerFact[] => [
  ...services
    .filter((e) => e.to?.script === worker.script)
    .map((e) => ({
      label: "Called by",
      value: [label(e.from), e.entrypoint && `entrypoint ${e.entrypoint}`]
        .filter(Boolean)
        .join(" · "),
    })),
  ...worker.config.consumers.flatMap((consumer) => [
    { label: "Consumes", value: consumer.queue },
    ...queues
      .filter((e) => e.to === worker.script && e.queue === consumer.queue)
      .map((e) => ({ label: "Produced by", value: label(e.from) })),
    ...(consumer.dead_letter_queue
      ? [{ label: "Dead letters", value: consumer.dead_letter_queue }]
      : []),
  ]),
];

// Something outside the App that starts one of its Workers.
type Entry = {
  key: string;
  to: string;
  glyph: GlyphId;
  label: string;
  value: string;
  url?: string;
};

/**
 * Where an App is entered: each Worker's public hostnames, its Tailscale
 * Service, its crons, and any queue no other Worker of the App fills. The
 * primary Worker always answers the App's own port, which shows only when it
 * has no address.
 */
const entriesOf = (
  app: AppStatus,
  workers: readonly WorkerConfig[],
  queues: readonly QueueEdge[],
): Entry[] =>
  workers.flatMap(({ script, role, config }) => {
    const { service, public: exposed } =
      app.workers.find((worker) => worker.script === script) ?? {};
    const entry = (kind: string, value: string, rest: Omit<Entry, "key" | "to" | "value">) => ({
      key: `entry:${script}:${kind}:${value}`,
      to: script,
      value,
      ...rest,
    });
    const addresses = [
      ...(exposed?.hostnames ?? []).map((hostname) =>
        entry("public", hostname, {
          glyph: "requests",
          label: "Public domain",
          url: `https://${hostname}`,
        }),
      ),
      ...(service?.url
        ? [
            entry("tailnet", new URL(service.url).host, {
              glyph: "requests",
              label: "Tailnet",
              url: service.url,
            }),
          ]
        : []),
    ];
    return [
      ...addresses,
      ...(addresses.length === 0 && role === "primary"
        ? [entry("port", "Loopback only", { glyph: "requests", label: "App port" })]
        : []),
      ...config.crons.map((cron) => entry("cron", cron, { glyph: "cron", label: "Cron" })),
      ...config.consumers
        .filter(({ queue }) => !queues.some((e) => e.to === script && e.queue === queue))
        .map(({ queue }) => entry("queue", queue, { glyph: "queue", label: "Queue" })),
    ];
  });

/**
 * The Workers leading from one of `roots` to `target`, both included, over
 * service bindings and queues; `undefined` when nothing leads there.
 */
const pathTo = (
  target: string,
  roots: readonly string[],
  queues: readonly QueueEdge[],
  services: readonly ServiceEdge[],
): string[] | undefined => {
  const next = (from: string) => [
    ...services.flatMap((e) => (e.from === from && e.to ? [e.to.script] : [])),
    ...queues.flatMap((e) => (e.from === from ? [e.to] : [])),
  ];
  const search = (paths: string[][], seen: ReadonlySet<string>): string[] | undefined => {
    const found = paths.find((path) => path.at(-1) === target);
    if (found || paths.length === 0) return found;
    const further = paths
      .flatMap((path) => next(path.at(-1)!).map((script) => [...path, script]))
      .filter((path) => !seen.has(path.at(-1)!));
    return search(further, new Set([...seen, ...further.map((path) => path.at(-1)!)]));
  };
  return search(
    roots.map((root) => [root]),
    new Set(roots),
  );
};

const EntryCard = <M>(h: Html.H<M>, { key, glyph, label, value, url }: Entry) =>
  h.div
    .attr("data-wire", key)
    .class(CARD, "flex min-w-0 items-center gap-3 px-4 py-2.5")
    .children(
      Glyph(h, glyph),
      h.div
        .class("flex min-w-0 flex-col")
        .children(
          h.span.class("text-[12px] text-muted").children(label),
          url === undefined
            ? Cut(h, value).class("font-mono text-[12px] text-ink")
            : h.a
                .attrs({ href: url, target: "_blank", rel: "noreferrer", title: url })
                .class(
                  "truncate font-mono text-[12px] text-ink decoration-edge underline-offset-4 hover:text-soft hover:underline",
                )
                .children(value),
        ),
    );

/**
 * One Worker's bindings, linked to the Workers they reach.
 */
const outputsOf = (
  worker: WorkerConfig,
  queues: readonly QueueEdge[],
  services: readonly ServiceEdge[],
  ref: (script: string) => Ref,
): Output[] => {
  const own = services.filter((e) => e.from === worker.script);
  return [
    ...sectionsOf(worker.config).map((section) => ({
      key: `out:${section.label}`,
      kind: section.kind,
      label: section.label,
      rows: section.rows.flatMap((row): OutRow[] => {
        if (section.kind !== "queue") return [row];
        const consumers = queues.filter((e) => e.from === worker.script && e.queue === row.target);
        if (consumers.length === 0) return [row];
        return consumers.map((e) => ({ ...row, via: { text: "consumed by", ref: ref(e.to) } }));
      }),
    })),
    {
      key: "out:services",
      kind: "worker" as const,
      label: "Service binding",
      rows: own.map((edge) => ({
        name: edge.binding,
        target: edge.service,
        note:
          [edge.entrypoint && `entrypoint ${edge.entrypoint}`, edge.to ? undefined : UNRESOLVED]
            .filter(Boolean)
            .join(" · ") || undefined,
        ref: edge.to && ref(edge.to.script),
      })),
    },
  ].filter((output) => output.rows.length > 0);
};

// Where a Worker's wires meet it.
const workerWire = (script: string) => `worker:${script}`;

// One of the App's Workers, the same size whether or not it is selected.
const WorkerCard = <M>(
  h: Html.H<M>,
  options: {
    worker: WorkerConfig;
    label: string;
    triggers: readonly WorkerFact[];
    selected: boolean;
    onSelect: Select<M>;
  },
) => {
  const { worker, label, triggers, selected, onSelect } = options;
  const { access } = worker;
  const facts: WorkerFact[] = [
    { label: "Script", value: worker.script },
    { label: "Artifact", value: worker.artifact.slice(0, 8) },
    ...(access
      ? [
          { label: "Ingress", value: "Tailnet Access" },
          { label: "Access policies", value: String(access.policyCount) },
          { label: "Access digest", value: access.digest },
        ]
      : []),
    ...triggers,
  ];
  return h.button
    .attrs({
      type: "button",
      "aria-label": `Worker ${label}`,
      "aria-pressed": selected ? "true" : "false",
      "data-wire": workerWire(worker.script),
    })
    .on("click", onSelect(worker.script))
    .class(
      "flex w-full min-w-0 cursor-pointer flex-col rounded-[12px] border border-hair bg-panel text-left transition-colors hover:border-edge aria-pressed:border-violet aria-pressed:bg-raised",
    )
    .children(
      h.span
        .class("flex h-11 w-full min-w-0 items-center gap-2 px-4 text-[14px] font-medium")
        .children(
          Glyph(h, "worker"),
          h.span.class("truncate").children(label),
          worker.role === "primary" && Tag(h, "neutral").class("ml-auto").children("Primary"),
        ),
      h.span
        .class("flex w-full flex-col gap-2 border-t border-hair px-4 py-3")
        .children(
          facts.map(({ label, value }) =>
            Fact(h, label, Code(h, value).class("truncate").attr("title", value)),
          ),
        ),
    );
};

/**
 * An App as a graph that fills the page: its entry points, the Workers they
 * reach directly, and the selected Worker's bindings. A Worker reached only
 * from another one is opened from that one's bindings, and then follows it.
 * Without a known selection the primary Worker is selected.
 *
 * @param h - The view's builders.
 * @param options - Matching public snapshot data and Worker navigation.
 * @returns The App's accessible Worker overview.
 */
export const WorkerOverview = <M>(h: Html.H<M>, options: WorkerOverviewOptions<M>) => {
  const { app, config, onSelectWorker } = options;
  // The router is generated: its routes are the entry points themselves.
  const workers = inOrder(workersIn(config)).filter((worker) => worker.role !== "router");
  const queues = queueEdgesOf(workers);
  const services = serviceEdgesOf(app.name, workers);
  const primary = focusedWorker(workers, undefined)?.script;
  const onSelect = (script: string) => onSelectWorker(script === primary ? undefined : script);
  const label = (script: string) => {
    const found = workers.find((w) => w.script === script);
    return found ? shortName(app.name, found) : script;
  };
  const selected = focusedWorker(workers, options.worker);
  const notice = configNotice(config, CONFIG_WORDING);
  const outputs = selected
    ? outputsOf(selected, queues, services, (script) => ({ script, label: label(script) }))
    : [];
  const entries = entriesOf(app, workers, queues);
  const entered = workers.map((w) => w.script).filter((s) => entries.some((e) => e.to === s));
  // A Worker nothing leads to is still listed, or it could never be opened.
  const listed = workers.filter(
    ({ script }) =>
      entered.includes(script) || pathTo(script, entered, queues, services) === undefined,
  );
  const path = selected
    ? (pathTo(
        selected.script,
        listed.map((w) => w.script),
        queues,
        services,
      ) ?? [])
    : [];
  const followed = path.slice(1).flatMap((script) => workers.filter((w) => w.script === script));
  const edges: Edge[] = [
    ...entries.map(({ key, to }) => ({ from: key, to: workerWire(to) })),
    ...path.slice(1).map((script, i) => ({ from: workerWire(path[i]!), to: workerWire(script) })),
    ...(selected ? outputs.map(({ key }) => ({ from: workerWire(selected.script), to: key })) : []),
  ];
  const cardOf = (worker: WorkerConfig) =>
    WorkerCard(h, {
      worker,
      label: label(worker.script),
      triggers: triggersOf(worker, queues, services, label),
      selected: worker === selected,
      onSelect,
    });
  // Names a card after its Worker, so selecting another one unfolds its own.
  const placed = <C extends View.Input<M>>(key: string, card: C) => {
    const name = `${selected?.script ?? app.name}-${key}`;
    return h.div
      .key(name)
      .style({
        viewTransitionName: `binding-${name}`.replaceAll(/[^\w-]/g, "-"),
        viewTransitionClass: "binding",
      })
      .children(card);
  };

  return h.section
    .attrs({ "aria-label": "Worker overview", "data-fill-viewport": "" })
    .class("dish-grid flex min-h-0 flex-1 overflow-auto rounded-[12px] border border-hair p-6")
    .children(
      // Held to the left, so a Worker that joins on the right moves nothing.
      h.div.class("relative my-auto mr-auto flex w-max items-center gap-10").children(
        Wires(h, { props: { edges, loops: [] } }),
        entries.length > 0 &&
          h.ul
            .attr("aria-label", "Entry points")
            .class("flex w-[272px] shrink-0 flex-col gap-3")
            .children(entries.map((entry) => h.li.key(entry.key).children(EntryCard(h, entry)))),
        listed.length > 0 &&
          h.ul
            .attr("aria-label", "Workers")
            .class("flex w-[270px] shrink-0 flex-col gap-3")
            .children(listed.map((worker) => h.li.key(worker.script).children(cardOf(worker)))),
        followed.map((worker) =>
          h.div
            .key(`followed-${worker.script}`)
            .class("w-[270px] shrink-0")
            .children(placed(`worker-${worker.script}`, cardOf(worker))),
        ),
        h.div
          .class("flex shrink-0 flex-col gap-3", (notice || outputs.length > 0) && "w-[290px]")
          .children(
            notice &&
              placed(
                "notice",
                Panel(h, {
                  wire: "notice",
                  header: ["Bindings"],
                  count: 0,
                  children: Empty(h, notice.text),
                }),
              ),
            !notice &&
              outputs.length === 0 &&
              placed("none", h.div.class(CARD).children(Empty(h, "No bindings"))),
            outputs.map((output) => placed(output.key, OutputCard(h, output, onSelect))),
          ),
      ),
    );
};
