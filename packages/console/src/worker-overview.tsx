// The App map navigates a focused Worker graph: its inputs on the left,
// the Worker in the middle, and its bindings grouped by kind on the right.
import {
  ArrowRight,
  Clock,
  Globe,
  Inbox,
  Network,
  PhoneIncoming,
  type LucideIcon,
} from "lucide-react";
import { useId, useLayoutEffect, useRef, useState, type ReactNode } from "react";
import {
  CARD,
  Empty,
  FleetCard,
  isRouter,
  KINDS,
  Panel,
  queueEdgesOf,
  ROLE_LABEL,
  sectionsOf,
  serviceEdgesOf,
  UNRESOLVED,
  Wires,
  workerServiceName,
  type Kind,
  type QueueEdge,
  type ServiceEdge,
} from "./bindings-strip.tsx";
import type { WorkerConfig } from "./config.ts";
import { configNotice } from "./data.ts";
import { version } from "./format.ts";
import { appHealth, readyInstances, type AppStatus } from "./status.ts";
import { cn, ConvergedTag, HEALTH, StatusDot, Tag } from "./ui/ui.tsx";
import type { AppWorkers } from "./config.ts";
import type { DataState } from "./data.ts";

/**
 * Snapshot data and URL-backed Worker focus for the App overview.
 */
export type WorkerOverviewProps = {
  app: AppStatus;
  workers: DataState<AppWorkers | null>;
  worker: string | undefined;
  onSelectWorker: (script: string | undefined) => void;
};

const CANVAS = {
  backgroundImage: "radial-gradient(circle, #1b1b20 1.1px, transparent 1.1px)",
  backgroundSize: "19px 19px",
};

// `mailer` from `organismsample-mailer-dev-p3rr66xq2k`: Alchemy's generated
// `organism<app>-<name>-<stage>-<hash>` names, else the script itself.
const shortName = (app: string, worker: Pick<WorkerConfig, "role" | "script">) => {
  if (isRouter(worker)) return "router";
  const prefix = `organism${app}-`;
  if (!worker.script.startsWith(prefix)) return worker.script;
  const rest = worker.script.slice(prefix.length).split("-");
  return rest.length > 2 ? rest.slice(0, -2).join("-") : worker.script;
};

// Fleet → router → Anchor → whatever the Anchor reaches through service
// bindings, breadth first, then any Worker nothing calls.
const flowOrder = (workers: readonly WorkerConfig[], services: readonly ServiceEdge[]) => {
  const start = [...workers.filter(isRouter), ...workers.filter((w) => w.role === "anchor")].map(
    (w) => w.script,
  );
  const seen = new Set<string>();
  const queue = [...start];
  const order: string[] = [];
  while (queue.length > 0) {
    const script = queue.shift()!;
    if (seen.has(script)) continue;
    seen.add(script);
    order.push(script);
    services
      .filter((edge) => edge.from === script && !edge.workerService && edge.to)
      .forEach((edge) => queue.push(edge.to!.script));
  }
  return [...order, ...workers.map((w) => w.script).filter((s) => !seen.has(s))].flatMap((script) =>
    workers.filter((w) => w.script === script),
  );
};

// ---------------------------------------------------------------------------
// The App map band.

type MapEdge = { from: string; to: string; label: string; queue: boolean };

const FLEET = "fleet";
const mapWire = (script: string) => `map:${script}`;

type Placed = MapEdge & { kind: "line" | "over" | "under"; level: number };

// Adjacent forward edges run straight between their pills; edges against the
// flow arc over the band, edges skipping a pill arc under it, each a level
// higher than the arcs it spans.
const placeEdges = (edges: readonly MapEdge[], order: readonly string[]): Placed[] => {
  const used = new Set<string>();
  const levels = { over: [] as [number, number][], under: [] as [number, number][] };
  return edges.map((edge) => {
    const a = order.indexOf(edge.from);
    const b = order.indexOf(edge.to);
    const pair = `${a}:${b}`;
    if (b === a + 1 && !used.has(pair)) {
      used.add(pair);
      return { ...edge, kind: "line", level: 0 };
    }
    const kind = b < a ? "over" : "under";
    const lo = Math.min(a, b);
    const hi = Math.max(a, b);
    const level = levels[kind].filter(([l, h]) => !(h <= lo || l >= hi)).length + 1;
    levels[kind].push([lo, hi]);
    return { ...edge, kind, level };
  });
};

const ARC_BASE = 22;
const ARC_STEP = 14;

type MapPath = { d: string; queue: boolean; hot: boolean; label: string; x: number; y: number };

const MapWires = ({ placed, focus }: { placed: readonly Placed[]; focus: string | undefined }) => {
  const svg = useRef<SVGSVGElement>(null);
  const [paths, setPaths] = useState<MapPath[]>([]);
  const marker = useId();
  const hotMarker = useId();
  useLayoutEffect(() => {
    const el = svg.current?.parentElement;
    if (!el) return;
    const measure = () => {
      const base = el.getBoundingClientRect();
      const at = (key: string) =>
        el.querySelector(`[data-map="${CSS.escape(key)}"]`)?.getBoundingClientRect();
      const next = placed.flatMap((edge): MapPath[] => {
        const a = at(edge.from);
        const b = at(edge.to);
        if (!a || !b) return [];
        const hot = focus !== undefined && (edge.from === focus || edge.to === focus);
        const ax = a.left + a.width / 2 - base.left;
        const bx = b.left + b.width / 2 - base.left;
        if (edge.kind === "line") {
          const x1 = a.right - base.left;
          const x2 = b.left - base.left - 3;
          const y = a.top + a.height / 2 - base.top;
          return [
            {
              d: `M ${x1} ${y} H ${x2}`,
              queue: edge.queue,
              hot,
              label: edge.label,
              x: (x1 + x2) / 2,
              y: y - 7,
            },
          ];
        }
        const over = edge.kind === "over";
        const y = (over ? a.top : a.bottom) - base.top;
        const h = (ARC_BASE + (edge.level - 1) * ARC_STEP) * (over ? -1 : 1);
        // Leave and enter a little off-centre so arcs and lines don't meet.
        const x1 = ax + (bx > ax ? 10 : -10);
        const x2 = bx + (bx > ax ? -10 : 10);
        const end = y + (over ? -3 : 3);
        return [
          {
            d: `M ${x1} ${y} C ${x1} ${y + h * 1.33}, ${x2} ${y + h * 1.33}, ${x2} ${end}`,
            queue: edge.queue,
            hot,
            label: edge.label,
            x: (x1 + x2) / 2,
            y: y + h + (over ? -4 : 12),
          },
        ];
      });
      setPaths((prev) => (JSON.stringify(prev) === JSON.stringify(next) ? prev : next));
    };
    measure();
    const observer = new ResizeObserver(measure);
    observer.observe(el);
    el.querySelectorAll("[data-map]").forEach((node) => observer.observe(node));
    return () => observer.disconnect();
  });
  const arrow = (id: string, stroke: string) => (
    <marker
      id={id}
      viewBox="0 0 8 8"
      refX="6"
      refY="4"
      markerWidth="8"
      markerHeight="8"
      orient="auto"
    >
      <path d="M1 1 L6 4 L1 7" fill="none" stroke={stroke} strokeWidth="1.5" />
    </marker>
  );
  return (
    <svg
      ref={svg}
      aria-hidden
      className="pointer-events-none absolute inset-0 size-full overflow-visible"
    >
      <defs>
        {arrow(marker, "rgb(255 255 255 / 0.25)")}
        {arrow(hotMarker, "rgb(152 117 255 / 0.9)")}
      </defs>
      {[...paths]
        .sort((a, b) => Number(a.hot) - Number(b.hot))
        .map(({ d, queue, hot, label, x, y }) => (
          <g key={`${d}:${label}`}>
            <path
              d={d}
              fill="none"
              stroke={hot ? "rgb(152 117 255 / 0.75)" : "rgb(255 255 255 / 0.22)"}
              strokeWidth={hot ? 1.5 : 1.25}
              strokeDasharray={queue ? "4 3" : undefined}
              markerEnd={`url(#${hot ? hotMarker : marker})`}
            />
            <text
              x={x}
              y={y}
              textAnchor="middle"
              strokeWidth={4}
              style={{ paintOrder: "stroke" }}
              className={cn(
                "stroke-canvas font-mono text-[10.5px]",
                hot ? "fill-white/70" : "fill-white/35",
              )}
            >
              {label}
            </text>
          </g>
        ))}
    </svg>
  );
};

const ROLE_SHORT = { router: "Router", anchor: "Anchor", member: undefined };

const WorkerPill = ({
  label,
  worker,
  selected,
  onSelect,
}: {
  label: string;
  worker: WorkerConfig;
  selected: boolean;
  onSelect: () => void;
}) => {
  const kind = KINDS.worker;
  return (
    <button
      type="button"
      data-map={mapWire(worker.script)}
      title={worker.script}
      aria-pressed={selected}
      onClick={onSelect}
      className={cn(
        "flex h-9 shrink-0 cursor-pointer items-center gap-2 rounded-full border bg-card pr-3.5 pl-3 shadow-card transition-colors",
        selected
          ? "border-lilac/60 bg-[#1a1626] shadow-[0_0_0_3px_rgb(152_117_255/0.12)]"
          : "border-white/8 hover:border-white/20 hover:bg-raise",
      )}
    >
      <kind.Icon
        className={cn("size-3.5", isRouter(worker) && !selected && "opacity-50")}
        style={{ color: kind.accent }}
      />
      <span
        className={cn(
          "font-mono text-[12.5px]",
          selected ? "text-white" : isRouter(worker) ? "text-white/55" : "text-white/85",
        )}
      >
        {label}
      </span>
      {worker.role !== "member" && (
        <span className="text-[11px] text-white/35">{ROLE_SHORT[worker.role]}</span>
      )}
    </button>
  );
};

const FleetPill = ({ app }: { app: AppStatus }) => (
  <div
    data-map={FLEET}
    title={`${readyInstances(app)}/${app.instances.length} Instances ready`}
    className="flex h-9 shrink-0 items-center gap-2 rounded-full border border-white/8 bg-card pr-3.5 pl-3 shadow-card"
  >
    <Network className="size-3.5 text-white/50" />
    <span className="text-[12.5px] font-[550] text-white/85">Fleet</span>
    <span className="text-[11px] text-white/35">
      {app.instances.length} {app.instances.length === 1 ? "Instance" : "Instances"}
    </span>
    <StatusDot tone={HEALTH[appHealth(app)].tone} />
  </div>
);

const AppMap = ({
  app,
  ordered,
  edges,
  focus,
  label,
  onSelect,
}: {
  app: AppStatus;
  ordered: readonly WorkerConfig[];
  edges: readonly MapEdge[];
  focus: string;
  label: (w: WorkerConfig) => string;
  onSelect: (script: string) => void;
}) => {
  const order = [FLEET, ...ordered.map((w) => mapWire(w.script))];
  const placed = placeEdges(edges, order);
  const room = (kind: Placed["kind"]) =>
    Math.max(0, ...placed.filter((p) => p.kind === kind).map((p) => p.level));
  const pad = (levels: number) => (levels === 0 ? 26 : ARC_BASE + levels * ARC_STEP + 12);
  return (
    <nav aria-label="App Worker map" className="relative">
      <span className="absolute top-0 left-0 text-[11px] font-[550] tracking-wide text-white/30 uppercase">
        App
      </span>
      <div className="overflow-x-auto">
        <div
          style={{ paddingTop: pad(room("over")), paddingBottom: pad(room("under")) }}
          className="relative mx-auto flex w-max items-center gap-[72px] px-2"
        >
          <MapWires placed={placed} focus={mapWire(focus)} />
          <FleetPill app={app} />
          {ordered.map((worker) => (
            <WorkerPill
              key={worker.script}
              label={label(worker)}
              worker={worker}
              selected={worker.script === focus}
              onSelect={() => onSelect(worker.script)}
            />
          ))}
        </div>
      </div>
    </nav>
  );
};

// ---------------------------------------------------------------------------
// The focused Worker's graph.

// A row naming another Worker, which focuses it when clicked.
type Ref = { script: string; label: string };

// A row reached from, or reaching, another Worker: `via.text` then its link.
type Via = { text: string; ref: Ref };

type InputRow = { name: string; note?: string | undefined; via?: Via | undefined };
type Input = { key: string; label: string; Icon: LucideIcon; rows: InputRow[] };

type OutRow = {
  name: string;
  target: string;
  note?: string | undefined;
  ref?: Ref | undefined;
  via?: Via | undefined;
};
type Output = { key: string; kind: Kind; label: string; rows: OutRow[] };

const RefLink = ({ target, onSelect }: { target: Ref; onSelect: (script: string) => void }) => (
  <button
    type="button"
    title={target.script}
    onClick={() => onSelect(target.script)}
    className="cursor-pointer truncate rounded-[4px] text-lilac underline decoration-lilac/30 underline-offset-2 hover:decoration-lilac"
  >
    {target.label}
  </button>
);

const ViaLine = ({ via, onSelect }: { via: Via; onSelect: (script: string) => void }) => (
  <span className="flex min-w-0 items-center gap-1.5 text-white/40">
    <span className="shrink-0">{via.text}</span>
    <RefLink target={via.ref} onSelect={onSelect} />
  </span>
);

const InputCard = ({ input, onSelect }: { input: Input; onSelect: (script: string) => void }) => (
  <section aria-label={input.label} className={cn(CARD, "flex flex-col overflow-hidden")}>
    <div
      data-wire={input.key}
      className="flex h-10 shrink-0 items-center gap-2 px-4 text-[13px] font-[550] text-white/90"
    >
      <input.Icon className="size-3.5 text-white/45" />
      {input.label}
      <Tag tone="neutral" className="ml-auto">
        {input.rows.length}
      </Tag>
    </div>
    <div className="flex flex-col border-t border-black/40 py-1">
      {input.rows.map((row) => (
        <div
          key={`${row.name}:${row.note}`}
          className="flex flex-col gap-0.5 px-4 py-2 font-mono text-[12px]"
        >
          <span title={row.name} className="truncate text-white/90">
            {row.name}
          </span>
          {row.via && <ViaLine via={row.via} onSelect={onSelect} />}
          {row.note && (
            <span title={row.note} className="truncate text-white/40">
              {row.note}
            </span>
          )}
        </div>
      ))}
    </div>
  </section>
);

const OutputCard = ({
  output,
  onSelect,
}: {
  output: Output;
  onSelect: (script: string) => void;
}) => {
  const kind = KINDS[output.kind];
  return (
    <section aria-label={output.label} className={cn(CARD, "flex flex-col overflow-hidden")}>
      <div
        data-wire={output.key}
        className="flex h-10 shrink-0 items-center gap-2 px-4 text-[13px] font-[550] text-white/90"
      >
        <kind.Icon className="size-3.5" style={{ color: kind.accent }} />
        {output.label}
        <Tag tone="neutral" className="ml-auto">
          {output.rows.length}
        </Tag>
      </div>
      <div className="flex flex-col gap-2 border-t border-black/40 px-4 py-3">
        {output.rows.map((row) => (
          <div
            key={`${row.name}:${row.target}`}
            className="flex flex-col gap-0.5 font-mono text-[12px]"
          >
            <div className="grid grid-cols-[minmax(0,1fr)_auto_minmax(0,1.3fr)] items-center gap-3">
              <span title={row.name} className="truncate text-white/90">
                {row.name}
              </span>
              <ArrowRight className="size-3.5 text-white/30" />
              <span className="flex min-w-0 items-center justify-end text-white/60">
                {row.ref ? (
                  <RefLink target={row.ref} onSelect={onSelect} />
                ) : (
                  <span title={row.target} className="truncate">
                    {row.target}
                  </span>
                )}
              </span>
            </div>
            {row.via && (
              <span className="flex justify-end">
                <ViaLine via={row.via} onSelect={onSelect} />
              </span>
            )}
            {row.note && (
              <span title={row.note} className="truncate text-right text-white/40">
                {row.note}
              </span>
            )}
          </div>
        ))}
      </div>
    </section>
  );
};

const Fact = ({ label, children }: { label: string; children: ReactNode }) => (
  <div className="flex items-center gap-3 text-[13px]">
    <span className="shrink-0 text-white/60">{label}</span>
    <span className="h-px flex-1 bg-white/8" />
    {children}
  </div>
);

const FocusCard = ({
  app,
  worker,
  label,
  multi,
  fleet,
}: {
  app: AppStatus;
  worker: WorkerConfig | undefined;
  label: string;
  multi: boolean;
  // Whether the Fleet card beside it already shows the Deployment facts.
  fleet: boolean;
}) => {
  const kind = KINDS.worker;
  const health = HEALTH[appHealth(app)];
  return (
    <section
      aria-label={worker ? `Worker ${worker.script}` : "Worker"}
      className={cn(
        CARD,
        "flex w-[300px] shrink-0 flex-col overflow-hidden",
        multi && "outline-lilac/25",
      )}
    >
      <div data-wire="focus" className="flex h-12 shrink-0 items-center gap-2 px-4">
        <kind.Icon className="size-4" style={{ color: kind.accent }} />
        <span title={worker?.script} className="truncate font-mono text-[14px] text-white">
          {label}
        </span>
        <span className="ml-auto flex items-center gap-2">
          {worker && (
            <Tag tone={isRouter(worker) ? "neutral" : "violet"}>{ROLE_LABEL[worker.role]}</Tag>
          )}
          <StatusDot tone={health.tone} />
        </span>
      </div>
      <div className="flex flex-col divide-y divide-black/40 border-t border-black/40">
        {worker && (
          <div className="flex flex-col gap-1 px-4 py-3">
            <span className="text-[13px] text-white/40">Script</span>
            <span className="font-mono text-[12px] break-all text-white/90">{worker.script}</span>
            {isRouter(worker) && (
              <span className="text-[12px] text-white/40">
                Generated by organism in front of the App's own Workers.
              </span>
            )}
          </div>
        )}
        {(worker || !fleet) && (
          <div className="flex flex-col gap-2.5 px-4 py-3">
            {worker?.access && !isRouter(worker) && (
              <>
                <Fact label="Ingress">
                  <Tag tone="violet">Tailnet Access</Tag>
                </Fact>
                <Fact label="Access policies">{worker.access.policyCount}</Fact>
                <Fact label="Access digest">
                  <span className="font-mono text-[12px] break-all text-white/90">
                    {worker.access.digest}
                  </span>
                </Fact>
              </>
            )}
            {worker && (
              <Fact label="Artifact">
                <span className="font-mono text-[12px] text-white/90">
                  {worker.artifact.slice(0, 8)}
                </span>
              </Fact>
            )}
            {!fleet && (
              <>
                <Fact label="Version">
                  <span className="font-mono text-[12px] text-white/90">
                    {version(app.version)}
                  </span>
                </Fact>
                <Fact label="Converged">
                  <ConvergedTag converged={app.converged} />
                </Fact>
                <Fact label="Instances">
                  <span className="font-mono text-[12px] text-white/90">
                    {readyInstances(app)}/{app.instances.length} ready
                  </span>
                </Fact>
              </>
            )}
          </div>
        )}
      </div>
    </section>
  );
};

/**
 * One Worker's inputs and outputs, the edges to other Workers naming them by
 * their short label.
 */
const focusGraph = (
  worker: WorkerConfig,
  queues: readonly QueueEdge[],
  services: readonly ServiceEdge[],
  ref: (script: string) => Ref,
  entry: boolean,
) => {
  const routed = services.filter((e) => e.workerService && e.to?.script === worker.script);
  const callers = services.filter((e) => !e.workerService && e.to?.script === worker.script);
  const inputs: Input[] = [
    {
      key: "in:requests",
      label: "Requests",
      Icon: Globe,
      rows: routed.map((edge) => ({
        name: workerServiceName(edge.to),
        via: { text: "via", ref: ref(edge.from) },
      })),
    },
    {
      key: "in:callers",
      label: "Called by",
      Icon: PhoneIncoming,
      rows: callers.map((edge) => ({
        name: edge.binding,
        note: edge.entrypoint && `entrypoint ${edge.entrypoint}`,
        via: { text: "from", ref: ref(edge.from) },
      })),
    },
    {
      key: "in:crons",
      label: isRouter(worker) ? "Crons · every Worker's" : "Crons",
      Icon: Clock,
      rows: worker.config.crons.map((name) => ({ name })),
    },
    {
      key: "in:queues",
      label: "Queue consumer",
      Icon: Inbox,
      rows: worker.config.consumers.flatMap((consumer) => {
        const producers = queues.filter(
          (e) => e.to === worker.script && e.queue === consumer.queue,
        );
        const dlq = consumer.dead_letter_queue && `dead letters → ${consumer.dead_letter_queue}`;
        if (producers.length === 0) return [{ name: consumer.queue, note: dlq }];
        return producers.map((e) => ({
          name: consumer.queue,
          note: dlq,
          via: { text: "from", ref: ref(e.from) },
        }));
      }),
    },
  ].filter((input) => input.rows.length > 0);

  const own = services.filter((e) => e.from === worker.script);
  const outputs: Output[] = [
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
      label: isRouter(worker) ? "Worker Services" : "Service binding",
      rows: own.map((edge) => ({
        name: edge.workerService ? workerServiceName(edge.to) : edge.binding,
        target: edge.service,
        note:
          [edge.entrypoint && `entrypoint ${edge.entrypoint}`, edge.to ? undefined : UNRESOLVED]
            .filter(Boolean)
            .join(" · ") || undefined,
        ref: edge.to && ref(edge.to.script),
      })),
    },
  ].filter((output) => output.rows.length > 0);
  return { inputs, outputs, entry };
};

const ColumnLabel = ({ children }: { children: ReactNode }) => (
  <span className="px-1 text-[11px] font-[550] tracking-wide text-white/30 uppercase">
    {children}
  </span>
);

/**
 * The Worker `worker` names among `workers`, else the anchor, else the
 * first: the one the App Overview focuses.
 */
export const focusedWorker = <W extends { script: string; role: string }>(
  workers: readonly W[],
  worker: string | undefined,
): W | undefined =>
  workers.find((w) => w.script === worker) ??
  workers.find((w) => w.role === "anchor") ??
  workers[0];

/**
 * Renders the App's request-flow map above the selected Worker's inputs,
 * deployment facts and bindings. Unknown focus falls back to the anchor.
 *
 * @param props - Matching public snapshot data and Worker navigation.
 * @returns The App's accessible Worker overview.
 */
export const WorkerOverview = ({
  app,
  workers: committed,
  worker,
  onSelectWorker,
}: WorkerOverviewProps) => {
  const appName = committed.data?.app ?? app.name;
  const workers = committed.data?.workers ?? [];
  const multi = workers.length > 1;
  const queues = queueEdgesOf(workers);
  const services = serviceEdgesOf(appName, workers);
  const ordered = flowOrder(workers, services);
  const label = (w: WorkerConfig) => shortName(appName, w);
  const ref = (script: string): Ref => {
    const found = workers.find((w) => w.script === script);
    return { script, label: found ? label(found) : script };
  };

  const focused = focusedWorker(workers, worker);
  const entryScript = ordered[0]?.script;
  const select = (script: string) => {
    const anchor = workers.find((w) => w.role === "anchor")?.script;
    onSelectWorker(script === anchor ? undefined : script);
  };

  const notice = configNotice(committed, {
    loading: "Loading config…",
    failed: "Couldn't read config",
    none: "No Version committed, so there are no bindings to show.",
  });

  const mapEdges: MapEdge[] = [
    ...(entryScript
      ? [{ from: FLEET, to: mapWire(entryScript), label: "requests", queue: false }]
      : []),
    ...services
      .filter((e) => e.to)
      .map((e) => ({
        from: mapWire(e.from),
        to: mapWire(e.to!.script),
        label: e.workerService ? (e.to!.role === "anchor" ? "anchor" : "service") : e.binding,
        queue: false,
      })),
    ...queues.map((e) => ({
      from: mapWire(e.from),
      to: mapWire(e.to),
      label: e.queue.length > 18 ? `${shortQueue(appName, e.queue)}` : e.queue,
      queue: true,
    })),
  ];

  const graph =
    focused && focusGraph(focused, queues, services, ref, focused.script === entryScript);
  // The Fleet feeds whichever Worker requests reach first.
  const fleetFeeds = !notice && graph?.entry;
  const wireEdges = [
    ...(fleetFeeds || notice ? [["worker", "focus"] as const] : []),
    ...(graph?.inputs ?? []).map((i) => [i.key, "focus"] as const),
    ...(notice ? [["focus", "notice"] as const] : []),
    ...(graph?.outputs ?? []).map((o) => ["focus", o.key] as const),
  ];

  return (
    <section
      aria-label="Worker overview"
      style={CANVAS}
      className="overflow-hidden rounded-[12px] bg-canvas shadow-frame"
    >
      {multi && !notice && focused && (
        <>
          <div className="px-6 pt-3 pb-1">
            <AppMap
              app={app}
              ordered={ordered}
              edges={mapEdges}
              focus={focused.script}
              label={label}
              onSelect={select}
            />
          </div>
          <div className="relative mx-6 border-t border-dashed border-white/10">
            <span className="absolute -top-2.5 left-0 bg-canvas pr-2 text-[11px] font-[550] tracking-wide text-white/30 uppercase">
              Worker · <span className="font-mono normal-case text-lilac">{label(focused)}</span>
            </span>
          </div>
        </>
      )}
      <div className="overflow-x-auto p-6">
        <div className="relative mx-auto flex w-max items-start gap-16">
          <Wires edges={wireEdges} loops={[]} />
          {(fleetFeeds || notice || (graph?.inputs.length ?? 0) > 0) && (
            <div className="flex w-[280px] shrink-0 flex-col gap-3">
              <ColumnLabel>Inputs</ColumnLabel>
              {(fleetFeeds || notice) && (
                <div className="[&>div]:w-full">
                  <FleetCard app={app} label="Fleet" />
                </div>
              )}
              {graph?.inputs.map((input) => (
                <InputCard key={input.key} input={input} onSelect={select} />
              ))}
            </div>
          )}
          <div className="flex shrink-0 flex-col gap-3">
            <ColumnLabel>{multi ? "Focused Worker" : "Worker"}</ColumnLabel>
            <FocusCard
              app={app}
              worker={notice ? undefined : focused}
              label={focused && !notice ? label(focused) : app.name}
              multi={multi}
              fleet={Boolean(fleetFeeds || notice)}
            />
          </div>
          <div className="flex w-[340px] shrink-0 flex-col gap-3">
            <ColumnLabel>Bindings</ColumnLabel>
            {notice && (
              <Panel wire="notice" header="Bindings" count={0} open onToggle={() => {}}>
                <Empty>{notice.text}</Empty>
              </Panel>
            )}
            {!notice && graph?.outputs.length === 0 && (
              <div data-wire="out:none" className={CARD}>
                <Empty>No bindings</Empty>
              </div>
            )}
            {graph?.outputs.map((output) => (
              <OutputCard key={output.key} output={output} onSelect={select} />
            ))}
          </div>
        </div>
      </div>
    </section>
  );
};

// `jobs` from `organismsample-jobs-dev-355hfdmmilzsi2at`, as Workers are named.
const shortQueue = (app: string, queue: string) =>
  shortName(app, { role: "member", script: queue });
