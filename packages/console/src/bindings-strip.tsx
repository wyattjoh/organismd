// The App's committed config as a Cloudflare-style strip over the App
// detail's Overview: what invokes the App on the left, its Fleet in the
// middle, and on the right its bindings, or for a multi-Worker App one card
// per Worker holding that Worker's own bindings, wired with measured SVG
// elbows.
import {
  Archive,
  ArrowRight,
  ChevronDown,
  Clock,
  Cpu,
  Cuboid,
  Database,
  FileStack,
  Inbox,
  KeyRound,
  Variable,
  type LucideIcon,
} from "lucide-react";
import { useId, useLayoutEffect, useRef, useState, type ReactNode } from "react";
import type { AppConfig, AppWorkers, WorkerConfig } from "./config.ts";
import { configNotice, type DataState } from "./data.ts";
import { bytes, duration, version } from "./format.ts";
import { appHealth, healthyNodes, nodeHealth, type AppStatus, type WorkerRole } from "./status.ts";
import { cn, ConvergedTag, HEALTH, NODE_HEALTH, StatusDot, Tag } from "./ui/ui.tsx";

// workflow-editor's accents, one per kind of binding.
const KINDS = {
  worker: { accent: "#9875ff", Icon: Cpu },
  d1: { accent: "#75caff", Icon: Database },
  r2: { accent: "#ffb575", Icon: Archive },
  kv: { accent: "#75ff77", Icon: KeyRound },
  queue: { accent: "#ff75e3", Icon: Inbox },
  do: { accent: "#75ffd3", Icon: Cuboid },
  assets: { accent: "#c9c9d6", Icon: FileStack },
  env: { accent: "#a99fc8", Icon: Variable },
} satisfies Record<string, { accent: string; Icon: LucideIcon }>;

type Kind = Exclude<keyof typeof KINDS, "worker">;

type Row = { name: string; target: string; note?: string | undefined };
type Section = { kind: Kind; label: string; rows: Row[] };

// A KV, D1, R2 or Queue producer binding's row: its name and the resource it names.
const resourceRows = (bindings: AppConfig["kv"]): Row[] =>
  bindings.map((b) => ({ name: b.binding, target: b.resource }));

const sectionsOf = (config: AppConfig): Section[] => {
  const sections: Section[] = [
    { kind: "d1", label: "D1 database", rows: resourceRows(config.d1) },
    { kind: "r2", label: "R2 bucket", rows: resourceRows(config.r2) },
    { kind: "kv", label: "KV namespace", rows: resourceRows(config.kv) },
    { kind: "queue", label: "Queue producer", rows: resourceRows(config.producers) },
    {
      kind: "do",
      label: "Durable Object",
      rows: config.durableObjects.map(({ name, class_name }) => {
        const container = config.containers.find((c) => c.class_name === class_name);
        return {
          name,
          target: class_name,
          note:
            container && `runs ${container.image.split("/").at(-1)} · ${container.instance_type}`,
        };
      }),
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

const ROLE_LABEL = {
  primary: "Primary Worker",
  cohosted: "Co-hosted Worker",
  router: "Router",
} satisfies Record<WorkerRole, string>;

// Requests reach the router first, then the Primary Worker, and Co-hosted
// Workers only through them; the cards read in that order.
const ROLE_ORDER = { router: 0, primary: 1, cohosted: 2 } satisfies Record<WorkerRole, number>;

// The wire key of a Worker's card. Script names are unique within a Commit,
// so edges between Workers can name their ends by script.
const workerWire = (script: string) => `worker:${script}`;

// One Worker of a multi-Worker App as its card draws it.
type WorkerCard = {
  wire: string;
  role: WorkerRole;
  script: string;
  sections: Section[];
};

const workerCardsOf = (workers: readonly WorkerConfig[]): WorkerCard[] =>
  workers
    .map(({ role, script, config }) => ({
      wire: workerWire(script),
      role,
      script,
      sections: sectionsOf(config),
    }))
    .sort((a, b) => ROLE_ORDER[a.role] - ROLE_ORDER[b.role]);

// What invokes the App, gathered from every Worker so a routed App's crons
// show once. Each kind of trigger lists unique entries in deploy order.
const triggersOf = (workers: readonly WorkerConfig[]) => {
  const configs = workers.map((worker) => worker.config);
  const crons = [...new Set(configs.flatMap((config) => config.crons))];
  const consumers = configs
    .flatMap((config) => config.consumers)
    .filter((consumer, index, all) => all.findIndex((c) => c.queue === consumer.queue) === index);
  return { crons, consumers };
};

// An elbow from (x1, y1) to (x2, y2) turning at the gap's midpoint.
const elbow = (x1: number, y1: number, x2: number, y2: number) => {
  const mx = (x1 + x2) / 2;
  const r = Math.min(8, Math.abs(y2 - y1) / 2);
  if (r < 1) return `M ${x1} ${y1} H ${x2}`;
  const dir = Math.sign(y2 - y1);
  return `M ${x1} ${y1} H ${mx - r} Q ${mx} ${y1} ${mx} ${y1 + dir * r} V ${y2 - dir * r} Q ${mx} ${y2} ${mx + r} ${y2} H ${x2}`;
};

// Draws each edge between the `data-wire` elements it names, re-measured on
// every render and resize.
const Wires = ({ edges }: { edges: readonly (readonly [string, string])[] }) => {
  const svg = useRef<SVGSVGElement>(null);
  const [paths, setPaths] = useState<string[]>([]);
  const marker = useId();
  useLayoutEffect(() => {
    // Our SVG ref is attached before this effect; the parent's ref isn't yet.
    const el = svg.current?.parentElement;
    if (!el) return;
    const measure = () => {
      const base = el.getBoundingClientRect();
      const at = (key: string) => el.querySelector(`[data-wire="${key}"]`)?.getBoundingClientRect();
      const next = edges.flatMap(([from, to]) => {
        const a = at(from);
        const b = at(to);
        if (!a || !b) return [];
        return [
          elbow(
            a.right - base.left,
            a.top + a.height / 2 - base.top,
            b.left - base.left - 3,
            b.top + b.height / 2 - base.top,
          ),
        ];
      });
      setPaths((prev) => (prev.join() === next.join() ? prev : next));
    };
    measure();
    const observer = new ResizeObserver(measure);
    observer.observe(el);
    el.querySelectorAll("[data-wire]").forEach((node) => observer.observe(node));
    return () => observer.disconnect();
  });
  return (
    <svg
      ref={svg}
      aria-hidden
      className="pointer-events-none absolute inset-0 size-full overflow-visible"
    >
      <defs>
        <marker
          id={marker}
          viewBox="0 0 8 8"
          refX="6"
          refY="4"
          markerWidth="8"
          markerHeight="8"
          orient="auto"
        >
          <path d="M1 1 L6 4 L1 7" fill="none" stroke="rgb(255 255 255 / 0.35)" strokeWidth="1.5" />
        </marker>
      </defs>
      {paths.map((d, i) => (
        <path
          key={i}
          d={d}
          fill="none"
          stroke="rgb(255 255 255 / 0.35)"
          strokeWidth="1.5"
          markerEnd={`url(#${marker})`}
        />
      ))}
    </svg>
  );
};

// Every card's frame: a hairline border with a fainter ring just outside it.
const CARD =
  "rounded-[10px] border border-white/8 bg-card shadow-card outline outline-offset-2 outline-white/6";

const Panel = ({
  wire,
  header,
  count,
  open,
  onToggle,
  className,
  children,
}: {
  wire: string;
  header: ReactNode;
  count: number;
  open: boolean;
  onToggle: () => void;
  className?: string | undefined;
  children: ReactNode;
}) => (
  <div className={cn(CARD, "flex flex-col overflow-hidden", className)}>
    <button
      type="button"
      data-wire={wire}
      aria-expanded={open}
      onClick={onToggle}
      className="flex h-12 shrink-0 cursor-pointer items-center gap-2 px-4 text-[14px] font-[550] text-white/90 transition-colors hover:bg-white/2"
    >
      {header}
      <Tag tone="neutral">{count}</Tag>
      <ChevronDown
        className={cn(
          "ml-auto size-4 text-white/50 transition-transform duration-200",
          open && "rotate-180",
        )}
      />
    </button>
    {open && <div className="flex flex-col border-t border-black/40">{children}</div>}
  </div>
);

const Empty = ({ children }: { children: ReactNode }) => (
  <p className="px-4 py-3 text-[13px] text-white/40">{children}</p>
);

const TriggerRow = ({ Icon, name, note }: { Icon: LucideIcon; name: string; note?: string }) => (
  <div className="flex flex-col gap-0.5 px-4 py-2.5 font-mono text-[12px]">
    <span className="flex items-center gap-2 text-white/90">
      <Icon className="size-3.5 shrink-0 text-white/40" />
      <span className="truncate">{name}</span>
    </span>
    {note && <span className="truncate pl-5.5 text-white/40">{note}</span>}
  </div>
);

const BindingRows = ({ section }: { section: Section }) => {
  const kind = KINDS[section.kind];
  return (
    <div className="flex flex-col gap-2 px-4 py-3">
      <span className="text-[13px] text-white/40">{section.label}</span>
      {section.rows.map((row) => (
        <div key={row.name} className="flex flex-col gap-0.5 font-mono text-[12px]">
          <div className="grid grid-cols-[minmax(0,1fr)_auto_minmax(0,1fr)] items-center gap-3">
            <span className="truncate text-white/90">{row.name}</span>
            <ArrowRight className="size-3.5 text-white/30" />
            <span className="flex min-w-0 items-center gap-1.5 text-white/60">
              <kind.Icon className="size-3.5 shrink-0" style={{ color: kind.accent }} />
              <span className="truncate">{row.target}</span>
            </span>
          </div>
          {row.note && <span className="truncate text-right text-white/40">{row.note}</span>}
        </div>
      ))}
    </div>
  );
};

const Fact = ({ label, children }: { label: string; children: ReactNode }) => (
  <div className="flex items-center gap-3 text-[13px]">
    <span className="shrink-0 text-white/70">{label}</span>
    <span className="h-px flex-1 bg-white/10" />
    {children}
  </div>
);

const WorkerTitle = ({ app, label }: { app: AppStatus; label: string }) => {
  const health = HEALTH[appHealth(app)];
  const worker = KINDS.worker;
  return (
    <>
      <worker.Icon className="size-4" style={{ color: worker.accent }} />
      <span className="text-[14px] font-[550] text-white/90">{label}</span>
      <Tag tone="neutral">
        {app.nodes.length} {app.nodes.length === 1 ? "Node" : "Nodes"}
      </Tag>
      <span className="ml-auto">
        <StatusDot tone={health.tone} />
      </span>
    </>
  );
};

const Deployment = ({ app }: { app: AppStatus }) => (
  <div className="flex flex-col gap-2.5 px-4 py-3">
    <span className="text-[13px] text-white/40">Deployment</span>
    <Fact label="Version">
      <span className="font-mono text-[12px] text-white/90">{version(app.version)}</span>
    </Fact>
    <Fact label="Converged">
      <ConvergedTag converged={app.converged} />
    </Fact>
  </div>
);

// The App's Fleet, shared by every Worker of the App, listing its Nodes as
// rows. A single-Worker App calls it the Worker.
const FleetCard = ({ app, label }: { app: AppStatus; label: string }) => {
  const healthy = healthyNodes(app);
  return (
    <div className={cn(CARD, "flex w-[300px] shrink-0 flex-col overflow-hidden")}>
      <div data-wire="worker" className="flex h-12 shrink-0 items-center gap-2 px-4">
        <WorkerTitle app={app} label={label} />
      </div>
      <div className="flex flex-col divide-y divide-black/40 border-t border-black/40">
        <Deployment app={app} />
        <div className="flex flex-col gap-2 px-4 py-3">
          <span className="text-[13px] text-white/40">
            Nodes · {healthy}/{app.nodes.length} healthy
          </span>
          {app.nodes.length === 0 && <span className="text-[13px] text-white/40">None</span>}
          {app.nodes.map((node) => {
            const health = NODE_HEALTH[nodeHealth(node)];
            return (
              <div key={node.id} className="flex items-center gap-2.5 font-mono text-[12px]">
                <StatusDot tone={health.tone} />
                <span className="truncate text-white/90">{node.name}</span>
                <span className="ml-auto shrink-0 text-white/40">
                  {node.healthy
                    ? `${duration(node.uptimeSeconds)} · ${bytes(node.celld?.rssBytes)}`
                    : health.label}
                </span>
              </div>
            );
          })}
        </div>
      </div>
    </div>
  );
};

const BindingSections = ({ sections }: { sections: Section[] }) => (
  <div className="flex flex-col divide-y divide-black/40">
    {sections.map((section) => (
      <BindingRows key={section.kind} section={section} />
    ))}
  </div>
);

// One Worker of a multi-Worker App, with its own bindings. The router is the
// generated infrastructure in front of the App's own Workers.
const WorkerPanel = ({
  card,
  open,
  onToggle,
}: {
  card: WorkerCard;
  open: boolean;
  onToggle: () => void;
}) => {
  const worker = KINDS.worker;
  return (
    <section aria-label={`Worker ${card.script}`}>
      <Panel
        wire={card.wire}
        header={
          <>
            <worker.Icon className="size-4 shrink-0" style={{ color: worker.accent }} />
            <span className="truncate font-mono text-[13px]">{card.script}</span>
            <span className="shrink-0 text-[13px] font-normal text-white/40">
              {ROLE_LABEL[card.role]}
            </span>
            {card.role === "router" && <Tag tone="neutral">Infrastructure</Tag>}
          </>
        }
        count={bindingCount(card.sections)}
        open={open}
        onToggle={onToggle}
      >
        {card.sections.length > 0 ? (
          <BindingSections sections={card.sections} />
        ) : (
          <Empty>No bindings</Empty>
        )}
      </Panel>
    </section>
  );
};

/**
 * The App's triggers, Fleet and bindings as one wired strip: a single-Worker
 * App's bindings in one panel, a multi-Worker App's in one card per Worker.
 *
 * @param app - The App as the live status reports it.
 * @param config - Its Workers' public configs from the same snapshot.
 */
export const BindingsStrip = ({
  app,
  config,
}: {
  app: AppStatus;
  config: DataState<AppWorkers | null>;
}) => {
  const workers = config.data?.workers ?? [];
  const [open, setOpen] = useState<Record<string, boolean>>({});
  // Triggers start collapsed, bindings and Worker cards open.
  const isOpen = (key: string) => open[key] ?? (key === "bindings" || key.startsWith("worker:"));
  const toggle = (key: string) => setOpen((prev) => ({ ...prev, [key]: !isOpen(key) }));

  const { crons, consumers } = triggersOf(workers);
  const triggers = [
    {
      key: "crons",
      label: "Crons",
      rows: crons.map((cron) => <TriggerRow key={cron} Icon={Clock} name={cron} />),
    },
    {
      key: "queues",
      label: "Queues",
      rows: consumers.map((consumer) => (
        <TriggerRow
          key={consumer.queue}
          Icon={Inbox}
          name={consumer.queue}
          note={consumer.dead_letter_queue && `dead letters → ${consumer.dead_letter_queue}`}
        />
      )),
    },
  ];
  // A multi-Worker App draws each Worker as its own card; a single-Worker
  // App keeps one Bindings panel, as the Fleet card is its Worker.
  const cards = workers.length > 1 ? workerCardsOf(workers) : undefined;
  const sections = workers.length === 1 ? sectionsOf(workers[0]!.config) : [];
  const edges = [
    ...triggers.map(({ key }) => [key, "worker"] as const),
    ...(cards ?? [{ wire: "bindings" }]).map(({ wire }) => ["worker", wire] as const),
  ];

  const notice = configNotice(config, {
    loading: "Loading config…",
    failed: "Couldn't read config",
    none: "No Version committed, so there are no bindings to show.",
  });

  return (
    <div
      style={{
        backgroundImage: "radial-gradient(circle, #1b1b20 1.1px, transparent 1.1px)",
        backgroundSize: "19px 19px",
      }}
      className="overflow-x-auto rounded-[12px] bg-canvas p-6 shadow-frame"
    >
      <div className="relative mx-auto flex w-max items-start gap-[72px]">
        <Wires edges={edges} />
        <div className="flex w-[260px] shrink-0 flex-col gap-3">
          {triggers.map(({ key, label, rows }) => (
            <Panel
              key={key}
              wire={key}
              header={label}
              count={rows.length}
              open={isOpen(key)}
              onToggle={() => toggle(key)}
            >
              {rows.length > 0 ? rows : <Empty>None</Empty>}
            </Panel>
          ))}
        </div>
        <FleetCard app={app} label={cards ? "Fleet" : "Worker"} />
        <div className="flex w-[340px] shrink-0 flex-col gap-3">
          {notice && (
            <Panel wire="bindings" header="Bindings" count={0} open onToggle={() => {}}>
              <Empty>{notice.text}</Empty>
            </Panel>
          )}
          {!notice &&
            cards?.map((card) => (
              <WorkerPanel
                key={card.wire}
                card={card}
                open={isOpen(card.wire)}
                onToggle={() => toggle(card.wire)}
              />
            ))}
          {!notice && !cards && (
            <Panel
              wire="bindings"
              header="Bindings"
              count={bindingCount(sections)}
              open={isOpen("bindings")}
              onToggle={() => toggle("bindings")}
            >
              <BindingSections sections={sections} />
            </Panel>
          )}
        </div>
      </div>
    </div>
  );
};
