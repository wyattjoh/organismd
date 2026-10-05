// PROTOTYPE: the App's committed config as a Cloudflare-style strip over the
// App detail's Overview: what invokes the Worker on the left, the Worker in
// the middle, its bindings on the right, wired with measured SVG elbows.
import {
  Archive,
  ArrowRight,
  ChevronDown,
  Clock,
  Cpu,
  Cuboid,
  Database,
  FileStack,
  Globe,
  Inbox,
  KeyRound,
  Variable,
  type LucideIcon,
} from "lucide-react";
import { useId, useLayoutEffect, useRef, useState, type ReactNode, type RefObject } from "react";
import type { AppConfig } from "../../config.ts";
import { useAppConfig } from "../../data.ts";
import { bytes, duration, version } from "../../format.ts";
import { appHealth, nodeHealth, type AppStatus, type NodeView } from "../../status.ts";
import { cn, HEALTH, NODE_HEALTH, StatusDot, Tag } from "../../ui/ui.tsx";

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

const sectionsOf = (config: AppConfig): Section[] =>
  [
    {
      kind: "d1" as const,
      label: "D1 database",
      rows: config.d1.map((b) => ({ name: b.binding, target: b.resource })),
    },
    {
      kind: "r2" as const,
      label: "R2 bucket",
      rows: config.r2.map((b) => ({ name: b.binding, target: b.resource })),
    },
    {
      kind: "kv" as const,
      label: "KV namespace",
      rows: config.kv.map((b) => ({ name: b.binding, target: b.resource })),
    },
    {
      kind: "queue" as const,
      label: "Queue producer",
      rows: config.producers.map((b) => ({ name: b.binding, target: b.resource })),
    },
    {
      kind: "do" as const,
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
      kind: "assets" as const,
      label: "Assets",
      rows: config.assets
        ? [{ name: config.assets.binding, target: `${config.assets.files} files` }]
        : [],
    },
    {
      kind: "env" as const,
      label: "Environment",
      rows: [
        ...config.vars.map((name) => ({ name, target: "var" })),
        ...config.json.map((name) => ({ name, target: "JSON" })),
        ...config.secrets.map((name) => ({ name, target: "brokered secret" })),
      ],
    },
  ].filter((section) => section.rows.length > 0);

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
const Wires = ({
  root,
  edges,
}: {
  root: RefObject<HTMLDivElement | null>;
  edges: readonly (readonly [string, string])[];
}) => {
  const [paths, setPaths] = useState<string[]>([]);
  const marker = useId();
  useLayoutEffect(() => {
    const el = root.current;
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
    <svg aria-hidden className="pointer-events-none absolute inset-0 size-full overflow-visible">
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

/**
 * How the strip draws the App's Nodes: `rows` lists them inside one Worker
 * card, `group` stacks a card per Node inside a Worker frame, and `wired`
 * draws each Node as its own card, wired to every trigger and to the bindings.
 */
export type NodesLayout = "rows" | "group" | "wired";

const WorkerTitle = ({ app }: { app: AppStatus }) => {
  const health = HEALTH[appHealth(app)];
  const worker = KINDS.worker;
  return (
    <>
      <worker.Icon className="size-4" style={{ color: worker.accent }} />
      <span className="text-[14px] font-[550] text-white/90">Worker</span>
      <Tag tone="neutral">
        {app.nodes.length} {app.nodes.length === 1 ? "Node" : "Nodes"}
      </Tag>
      <span className="ml-auto">
        <StatusDot tone={health.tone} live={health.tone !== "neutral"} />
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
      <Tag tone={app.converged ? "green" : "violet"}>{app.converged ? "Yes" : "No"}</Tag>
    </Fact>
  </div>
);

// One Worker card listing its Nodes as rows.
const FleetCard = ({ app }: { app: AppStatus }) => {
  const healthy = app.nodes.filter((node) => node.healthy).length;
  return (
    <div className={cn(CARD, "flex w-[300px] shrink-0 flex-col overflow-hidden")}>
      <div data-wire="worker" className="flex h-12 shrink-0 items-center gap-2 px-4">
        <WorkerTitle app={app} />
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
                <StatusDot tone={health.tone} live={health.tone === "green"} />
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

// One Node as its own card.
const NodeCard = ({ app, node, wire }: { app: AppStatus; node: NodeView; wire?: string }) => {
  const health = NODE_HEALTH[nodeHealth(node)];
  const serves = node.celld?.version;
  return (
    <div className={cn(CARD, "flex w-[300px] shrink-0 flex-col overflow-hidden")}>
      <div data-wire={wire} className="flex h-11 shrink-0 items-center gap-2.5 px-4">
        <StatusDot tone={health.tone} live={health.tone === "green"} />
        <span className="truncate font-mono text-[13px] text-white/90">{node.name}</span>
        <Tag tone={health.tone} className="ml-auto">
          {health.label}
        </Tag>
      </div>
      <div className="flex flex-col gap-2 border-t border-black/40 px-4 py-3">
        <Fact label="Serves">
          <span
            className={cn(
              "font-mono text-[12px]",
              serves && serves !== app.version ? "text-warn" : "text-white/90",
            )}
          >
            {version(serves)}
          </span>
        </Fact>
        <Fact label="Uptime">
          <span className="font-mono text-[12px] text-white/90">
            {duration(node.uptimeSeconds)}
          </span>
        </Fact>
        <Fact label="RSS · Cells">
          <span className="font-mono text-[12px] text-white/90">
            {bytes(node.celld?.rssBytes)} · {node.celld?.ownedCells ?? "—"}
          </span>
        </Fact>
      </div>
    </div>
  );
};

// A frame titled with the Worker, holding a card per Node.
const FleetGroup = ({ app }: { app: AppStatus }) => (
  <div className="flex w-[324px] shrink-0 flex-col gap-3 rounded-[14px] border border-dashed border-white/12 bg-white/1 p-3">
    <div data-wire="worker" className="-mx-3 flex h-9 shrink-0 items-center gap-2 px-4">
      <WorkerTitle app={app} />
    </div>
    <div className="flex items-center justify-between px-1 text-[12px]">
      <span className="text-white/40">Version</span>
      <span className="font-mono text-white/90">{version(app.version)}</span>
    </div>
    {app.nodes.length === 0 && <Empty>No Nodes</Empty>}
    {app.nodes.map((node) => (
      <NodeCard key={node.id} app={app} node={node} />
    ))}
  </div>
);

// Each Node on its own, under a shared Worker label.
const FleetWired = ({ app }: { app: AppStatus }) => (
  <div className="flex w-[300px] shrink-0 flex-col gap-3">
    <div className="flex h-6 items-center gap-2 px-1 text-[12px] text-white/40">
      <span>Worker · {version(app.version)}</span>
      <Tag tone={app.converged ? "green" : "violet"} className="ml-auto">
        {app.converged ? "Converged" : "Not converged"}
      </Tag>
    </div>
    {app.nodes.length === 0 && (
      <div data-wire="worker" className={CARD}>
        <Empty>No Nodes</Empty>
      </div>
    )}
    {app.nodes.map((node) => (
      <NodeCard key={node.id} app={app} node={node} wire={`node:${node.id}`} />
    ))}
  </div>
);

/**
 * The App's triggers, Worker and bindings as one wired strip.
 */
export const BindingsStrip = ({ app, nodes }: { app: AppStatus; nodes: NodesLayout }) => {
  const query = useAppConfig(app.name, app.version);
  const config = query.data;
  const root = useRef<HTMLDivElement>(null);
  const [open, setOpen] = useState<Record<string, boolean>>({});
  // Triggers start collapsed, Bindings open.
  const isOpen = (key: string) => open[key] ?? key === "bindings";
  const toggle = (key: string) => setOpen((prev) => ({ ...prev, [key]: !isOpen(key) }));

  const sections = config ? sectionsOf(config) : [];
  const triggers = [
    {
      key: "hosts",
      label: "Hosts",
      rows: app.hosts.map((host) => <TriggerRow key={host} Icon={Globe} name={host} />),
    },
    {
      key: "crons",
      label: "Crons",
      rows: (config?.crons ?? []).map((cron) => <TriggerRow key={cron} Icon={Clock} name={cron} />),
    },
    {
      key: "queues",
      label: "Queues",
      rows: (config?.consumers ?? []).map((consumer) => (
        <TriggerRow
          key={consumer.queue}
          Icon={Inbox}
          name={consumer.queue}
          note={consumer.dead_letter_queue && `dead letters → ${consumer.dead_letter_queue}`}
        />
      )),
    },
  ];
  const workers =
    nodes === "wired" && app.nodes.length > 0
      ? app.nodes.map((node) => `node:${node.id}`)
      : ["worker"];
  const edges = [
    ...triggers.flatMap(({ key }) => workers.map((worker) => [key, worker] as const)),
    ...workers.map((worker) => [worker, "bindings"] as const),
  ];

  const status = query.isPending
    ? "Loading config…"
    : query.isError
      ? `Couldn't read config: ${String(query.error)}`
      : config === null
        ? "No Version committed, so there are no bindings to show."
        : undefined;

  return (
    <div
      style={{
        backgroundImage: "radial-gradient(circle, #1b1b20 1.1px, transparent 1.1px)",
        backgroundSize: "19px 19px",
      }}
      className="overflow-x-auto rounded-[12px] bg-canvas p-6 shadow-frame"
    >
      <div ref={root} className="relative mx-auto flex w-max items-start gap-[72px]">
        <Wires root={root} edges={edges} />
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
        {nodes === "rows" && <FleetCard app={app} />}
        {nodes === "group" && <FleetGroup app={app} />}
        {nodes === "wired" && <FleetWired app={app} />}
        <div className="flex w-[340px] shrink-0 flex-col gap-3">
          {status && (
            <Panel wire="bindings" header="Bindings" count={0} open onToggle={() => {}}>
              <Empty>{status}</Empty>
            </Panel>
          )}
          {!status && (
            <Panel
              wire="bindings"
              header="Bindings"
              count={sections.reduce((n, s) => n + s.rows.length, 0)}
              open={isOpen("bindings")}
              onToggle={() => toggle("bindings")}
            >
              <div className="flex flex-col divide-y divide-black/40">
                {sections.map((section) => (
                  <BindingRows key={section.kind} section={section} />
                ))}
              </div>
            </Panel>
          )}
        </div>
      </div>
    </div>
  );
};
