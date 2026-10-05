// PROTOTYPE: the App's committed config as a Cloudflare-style strip over the
// App detail's Overview: what invokes the Worker on the left, the Worker in
// the middle, its bindings on the right, wired with measured SVG elbows.
import { ArrowRight, ChevronDown, Clock, Globe, Inbox, type LucideIcon } from "lucide-react";
import { useId, useLayoutEffect, useRef, useState, type ReactNode, type RefObject } from "react";
import type { AppConfig } from "../../config.ts";
import { useAppConfig } from "../../data.ts";
import { version } from "../../format.ts";
import { appHealth, type AppStatus } from "../../status.ts";
import { cn, HEALTH, StatusDot, Tag } from "../../ui/ui.tsx";
import { KINDS } from "./bindings-canvas.tsx";
import type { Kind } from "./graph.ts";

/**
 * How the strip draws the right column and the Worker card: `strip` has one
 * Bindings panel, `split` one panel per kind, and `merged` folds the
 * Overview's facts into the Worker card.
 */
export type StripLayout = "strip" | "split" | "merged";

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
  <div
    className={cn("flex flex-col overflow-hidden rounded-[12px] bg-card shadow-card", className)}
  >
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

const BindingRows = ({ section, titled }: { section: Section; titled: boolean }) => {
  const kind = KINDS[section.kind];
  return (
    <div className="flex flex-col gap-2 px-4 py-3">
      {titled && <span className="text-[13px] text-white/40">{section.label}</span>}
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

const WorkerCard = ({
  app,
  config,
  layout,
}: {
  app: AppStatus;
  config: AppConfig | null | undefined;
  layout: StripLayout;
}) => {
  const health = HEALTH[appHealth(app)];
  const healthy = app.nodes.filter((node) => node.healthy).length;
  const worker = KINDS.worker;
  return (
    <div className="flex w-[300px] shrink-0 flex-col overflow-hidden rounded-[12px] bg-card shadow-card">
      <div data-wire="worker" className="flex h-12 shrink-0 items-center gap-2 px-4">
        <worker.Icon className="size-4" style={{ color: worker.accent }} />
        <span className="truncate text-[14px] font-[550] text-white/90">{app.name}</span>
        <span className="ml-auto">
          <StatusDot tone={health.tone} live={health.tone !== "neutral"} />
        </span>
      </div>
      <div className="flex flex-col gap-2.5 border-t border-black/40 px-4 py-3">
        <span className="text-[13px] text-white/40">Deployment</span>
        <Fact label="Version">
          <span className="font-mono text-[12px] text-white/90">{version(app.version)}</span>
        </Fact>
        {layout === "merged" && config && (
          <Fact label="Artifact">
            <span className="max-w-[110px] truncate font-mono text-[12px] text-white/90">
              {config.artifact}
            </span>
          </Fact>
        )}
        <Fact label="Nodes">
          <Tag tone={healthy === app.nodes.length && healthy > 0 ? "green" : "amber"}>
            {healthy}/{app.nodes.length} healthy
          </Tag>
        </Fact>
        <Fact label="Converged">
          <Tag tone={app.converged ? "green" : "violet"}>{app.converged ? "Yes" : "No"}</Tag>
        </Fact>
      </div>
      {layout === "merged" && (
        <div className="flex flex-col gap-2.5 border-t border-black/40 px-4 py-3">
          <span className="text-[13px] text-white/40">Resources</span>
          <Fact label="Memory per Node">
            <span className="text-[12px] text-white/90">
              {app.memoryMb ? `${app.memoryMb} MB` : "Automatic"}
            </span>
          </Fact>
          <Fact label="Placement weight">
            <span className="text-[12px] text-white/90">{app.placementWeight ?? "Default"}</span>
          </Fact>
          {config && config.migrations.length > 0 && (
            <Fact label="Migrations">
              <span className="max-w-[120px] truncate font-mono text-[12px] text-white/90">
                {config.migrations.join(", ")}
              </span>
            </Fact>
          )}
        </div>
      )}
    </div>
  );
};

/**
 * The App's triggers, Worker and bindings as one wired strip.
 */
export const BindingsStrip = ({ app, layout }: { app: AppStatus; layout: StripLayout }) => {
  const query = useAppConfig(app.name, app.version);
  const config = query.data;
  const root = useRef<HTMLDivElement>(null);
  const [open, setOpen] = useState<Record<string, boolean>>({});
  const isOpen = (key: string, fallback: boolean) => open[key] ?? fallback;
  const toggle = (key: string, fallback: boolean) =>
    setOpen((prev) => ({ ...prev, [key]: !(prev[key] ?? fallback) }));

  const triggersOpen = layout === "split";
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
  const edges = [
    ...triggers.map(({ key }) => [key, "worker"] as const),
    ...(layout === "split"
      ? sections.map(({ kind }) => ["worker", kind] as const)
      : [["worker", "bindings"] as const]),
  ];

  const status = query.isPending
    ? "Loading config…"
    : query.isError
      ? `Couldn't read config: ${String(query.error)}`
      : config === null
        ? "No Version committed, so there are no bindings to show."
        : undefined;

  return (
    <div className="overflow-x-auto rounded-[12px] bg-canvas p-6 shadow-frame">
      <div ref={root} className="relative mx-auto flex w-max items-start gap-[72px]">
        <Wires root={root} edges={edges} />
        <div className="flex w-[260px] shrink-0 flex-col gap-3">
          {triggers.map(({ key, label, rows }) => (
            <Panel
              key={key}
              wire={key}
              header={label}
              count={rows.length}
              open={isOpen(key, triggersOpen)}
              onToggle={() => toggle(key, triggersOpen)}
            >
              {rows.length > 0 ? rows : <Empty>None</Empty>}
            </Panel>
          ))}
        </div>
        <WorkerCard app={app} config={config} layout={layout} />
        <div className="flex w-[340px] shrink-0 flex-col gap-3">
          {status && (
            <Panel wire="bindings" header="Bindings" count={0} open onToggle={() => {}}>
              <Empty>{status}</Empty>
            </Panel>
          )}
          {!status && layout !== "split" && (
            <Panel
              wire="bindings"
              header="Bindings"
              count={sections.reduce((n, s) => n + s.rows.length, 0)}
              open={isOpen("bindings", true)}
              onToggle={() => toggle("bindings", true)}
            >
              <div className="flex flex-col divide-y divide-black/40">
                {sections.map((section) => (
                  <BindingRows key={section.kind} section={section} titled />
                ))}
              </div>
            </Panel>
          )}
          {!status &&
            layout === "split" &&
            sections.map((section) => {
              const kind = KINDS[section.kind];
              return (
                <Panel
                  key={section.kind}
                  wire={section.kind}
                  header={
                    <>
                      <kind.Icon className="size-4" style={{ color: kind.accent }} />
                      {section.label}
                    </>
                  }
                  count={section.rows.length}
                  open={isOpen(section.kind, true)}
                  onToggle={() => toggle(section.kind, true)}
                >
                  <BindingRows section={section} titled={false} />
                </Panel>
              );
            })}
        </div>
      </div>
    </div>
  );
};
