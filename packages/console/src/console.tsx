// The console: workflow-editor's own shell. Icon rail, rounded main panel
// with breadcrumb topbar, stat cards, an Apps table, and an App detail with
// segmented tabs, its Overview tab opening on a wired strip of the App's
// committed bindings.
import {
  ArrowDown,
  ArrowUp,
  ArrowUpDown,
  Boxes,
  Cpu,
  LayoutGrid,
  Layers,
  Server,
  TriangleAlert,
} from "lucide-react";
import { useNavigate, useSearch } from "@tanstack/react-router";
import { Tooltip } from "radix-ui";
import { useState, type ReactNode } from "react";
import {
  bytes,
  ceilingBytes,
  cpu,
  duration,
  ofCeiling,
  percent,
  shareOfCeiling,
  version,
} from "./format.ts";
import {
  appHealth,
  healthyNodes,
  nodeHealth,
  type AppStatus,
  type NodeView,
  type Status,
} from "./status.ts";
import {
  Button,
  cn,
  ConvergedTag,
  Divider,
  HEALTH,
  NODE_HEALTH,
  SegmentedTabs,
  StatCard,
  StatusDot,
  Tag,
} from "./ui/ui.tsx";
import { WorkerOverview } from "./worker-overview.tsx";
import { AppLogs, logTarget } from "./logs-panel.tsx";
import { HydrationPanel } from "./hydration-panel.tsx";
import { configNotice, useAppWorkers, useStatus } from "./data.ts";

type Section = "overview" | "apps";

const RAIL: { section: Section; label: string; Icon: typeof Boxes }[] = [
  { section: "overview", label: "Overview", Icon: LayoutGrid },
  { section: "apps", label: "Apps", Icon: Boxes },
];

/**
 * The `/` route: fetches status and draws the shell around it.
 */
export const Console = () => {
  const search = useSearch({ from: "/" });
  const navigate = useNavigate({ from: "/" });
  const status = useStatus();

  if (status.isPending) {
    return <div className="grid h-dvh place-items-center text-white/40">Loading Organism…</div>;
  }
  if (status.isError) {
    return (
      <div className="grid h-dvh place-items-center text-err">
        Couldn't read status: {String(status.error)}
      </div>
    );
  }
  return (
    <Shell
      status={status.data}
      selected={search.app}
      updatedAt={status.dataUpdatedAt}
      connected={status.connected}
      onSelect={(app) =>
        navigate({ search: (prev) => ({ ...prev, app, worker: undefined }), replace: true })
      }
    />
  );
};

const Shell = ({
  status,
  selected,
  onSelect,
  updatedAt,
  connected,
}: {
  status: Status;
  selected: string | undefined;
  onSelect: (app: string | undefined) => void;
  updatedAt: number;
  connected: boolean;
}) => {
  const [section, setSection] = useState<Section>("overview");
  const app = status.apps.find((candidate) => candidate.name === selected);
  const health = app && HEALTH[appHealth(app)];

  return (
    <section className="flex h-dvh bg-canvas">
      <nav aria-label="Primary" className="flex w-[70px] shrink-0 flex-col items-center gap-8 py-5">
        <span className="grid size-9 place-items-center rounded-[10px] bg-accent shadow-accent">
          <Layers className="size-5" />
        </span>
        <ul className="relative flex flex-col gap-2.5">
          <span
            aria-hidden
            style={{
              transform: `translateY(${RAIL.findIndex((r) => r.section === section) * 46}px)`,
            }}
            className="absolute top-2 left-[-17px] h-5 w-0.5 rounded-r-[4px] bg-white shadow-[2px_0_8px_1px_rgb(255_255_255/0.25)] transition-transform duration-300 ease-smooth-in-out"
          />
          {RAIL.map(({ section: target, label, Icon }) => (
            <li key={target}>
              <Tooltip.Root>
                <Tooltip.Trigger asChild>
                  <Button
                    variant="nav"
                    size="icon-lg"
                    aria-label={label}
                    aria-current={section === target && !app ? "page" : undefined}
                    onClick={() => {
                      setSection(target);
                      onSelect(undefined);
                    }}
                  >
                    <Icon className="size-[18px]" />
                  </Button>
                </Tooltip.Trigger>
                <Tooltip.Portal>
                  <Tooltip.Content
                    side="right"
                    sideOffset={8}
                    className="rounded-[8px] bg-field px-2 py-1 text-[12px] text-white shadow-raised"
                  >
                    {label}
                  </Tooltip.Content>
                </Tooltip.Portal>
              </Tooltip.Root>
            </li>
          ))}
        </ul>
      </nav>

      <div className="flex min-w-0 flex-1 p-1.5 pl-0">
        <div className="flex min-w-0 flex-1 flex-col overflow-hidden rounded-[10px] bg-panel shadow-frame">
          <header className="flex h-14 shrink-0 items-center gap-3 px-5">
            <Button variant="crumb" size="crumb" onClick={() => onSelect(undefined)}>
              Organism
            </Button>
            <span className="text-ink/20">/</span>
            {app && health ? (
              <>
                <Button variant="crumb" size="crumb" onClick={() => onSelect(undefined)}>
                  Apps
                </Button>
                <span className="text-ink/20">/</span>
                <span className="text-[14px] font-[550] text-ink/90">{app.name}</span>
                <Tag tone={health.tone}>{health.label}</Tag>
              </>
            ) : (
              <span className="font-mono text-[13px] text-ink/90">{status.id}</span>
            )}
            <span className="ml-auto flex items-center gap-3 text-[12px] text-white/40">
              <StatusDot tone={connected ? "green" : "amber"} />
              {connected ? "Live" : "Reconnecting"} · updated{" "}
              {new Date(updatedAt).toLocaleTimeString()}
              <Tag tone="neutral">Read-only</Tag>
            </span>
          </header>
          <Divider />
          <div className="min-h-0 flex-1 overflow-y-auto p-5">
            <div className="mx-auto w-full max-w-[1200px]">
              {app ? (
                <AppDetail app={app} />
              ) : (
                <Overview status={status} section={section} onSelect={onSelect} />
              )}
            </div>
          </div>
        </div>
      </div>
    </section>
  );
};

const Overview = ({
  status,
  section,
  onSelect,
}: {
  status: Status;
  section: Section;
  onSelect: (app: string) => void;
}) => {
  const nodes = status.apps.reduce((n, app) => n + app.nodes.length, 0);
  const healthy = status.apps.reduce((n, app) => n + healthyNodes(app), 0);
  const converged = status.apps.filter((app) => app.converged).length;
  const [sort, setSort] = useState<AppSort | null>(null);

  return (
    <div className="flex animate-fade-in flex-col gap-5">
      {section === "overview" && (
        <div className="grid grid-cols-1 gap-3 sm:grid-cols-3">
          <StatCard icon={<Boxes className="size-5" />} label="Apps" value={status.apps.length} />
          <StatCard
            icon={<Server className="size-5" />}
            label="Healthy Nodes"
            value={healthy}
            unit={`/${nodes}`}
          />
          <StatCard
            icon={<Cpu className="size-5" />}
            label="Converged"
            value={converged}
            unit={`/${status.apps.length}`}
          />
        </div>
      )}
      <AppsTable apps={status.apps} sort={sort} onSort={setSort} onSelect={onSelect} />
    </div>
  );
};

/**
 * The direction the Apps table sorts its memory use column in.
 */
export type AppSort = "ascending" | "descending";

/**
 * The sort a click on the memory use header switches to: the heaviest App
 * first, then reversed on each further click.
 */
export const nextSort = (sort: AppSort | null): AppSort =>
  sort === "descending" ? "ascending" : "descending";

const SORT_ICON = { ascending: ArrowUp, descending: ArrowDown } as const;

/**
 * A column a table can sort by, with its current direction.
 */
type SortableColumn = { label: string; sort: AppSort | null; onSort: () => void };

const appColumns =
  "grid grid-cols-[minmax(180px,1.2fr)_minmax(120px,0.8fr)_minmax(120px,0.8fr)_minmax(140px,1fr)_minmax(260px,1.2fr)_minmax(100px,0.6fr)]";

const headerClass = "flex items-center px-5 text-[14px] text-white/50 text-etched";

const TableFrame = ({
  label,
  columns,
  head,
  children,
}: {
  label: string;
  columns: string;
  head: (string | SortableColumn)[];
  children: ReactNode;
}) => (
  <div className="relative overflow-x-auto rounded-[12px] shadow-frame">
    <div role="table" aria-label={label} className="min-w-[900px] bg-panel">
      <div role="row" className={cn(columns, "h-11 bg-header")}>
        {head.map((column) => {
          if (typeof column === "string") {
            return (
              <span key={column} role="columnheader" className={headerClass}>
                {column}
              </span>
            );
          }
          const Icon = column.sort ? SORT_ICON[column.sort] : ArrowUpDown;
          return (
            <span
              key={column.label}
              role="columnheader"
              aria-sort={column.sort ?? undefined}
              className={headerClass}
            >
              <button
                type="button"
                onClick={column.onSort}
                className="flex cursor-pointer items-center gap-1.5 transition-colors hover:text-white/70"
              >
                {column.label}
                <Icon className="size-3.5" />
              </button>
            </span>
          );
        })}
      </div>
      {children}
    </div>
  </div>
);

/**
 * An App's memory use: its fullest Node's in-use bytes as a fraction of that
 * Node's ceiling, or `null` when no Node reports both.
 */
export const memoryUse = (app: AppStatus): number | null =>
  app.nodes.reduce<number | null>((highest, node) => {
    const share = shareOfCeiling(node.celld?.inUseBytes, node.memoryMb);
    if (share === null) return highest;
    return highest === null || share > highest ? share : highest;
  }, null);

/**
 * Orders Apps by memory use in the given direction, keeping status order
 * between equals and Apps without a figure last.
 */
const sortApps = (apps: readonly AppStatus[], sort: AppSort | null): readonly AppStatus[] => {
  if (!sort) return apps;
  const direction = sort === "ascending" ? 1 : -1;
  return apps.toSorted((a, b) => {
    const left = memoryUse(a);
    const right = memoryUse(b);
    if (left === null || right === null) return (left === null ? 1 : 0) - (right === null ? 1 : 0);
    return (left - right) * direction;
  });
};

/**
 * celld's memory pressure and shedding as tags, or nothing for a calm Node.
 */
const PressureTags = ({
  pressured,
  shedding,
}: {
  pressured: boolean | null | undefined;
  shedding: string | null | undefined;
}) => (
  <>
    {pressured && <Tag tone="amber">Pressured</Tag>}
    {shedding && <Tag tone="red">Shedding: {shedding}</Tag>}
  </>
);

/**
 * The Apps table: each App's health, Version, Nodes and memory use, flagged
 * when any of its Nodes is pressured or shedding.
 */
export const AppsTable = ({
  apps,
  sort,
  onSort,
  onSelect,
}: {
  apps: readonly AppStatus[];
  sort: AppSort | null;
  onSort: (sort: AppSort) => void;
  onSelect: (app: string) => void;
}) => (
  <TableFrame
    label="Apps"
    columns={appColumns}
    head={[
      "App",
      "Status",
      "Version",
      "Nodes",
      { label: "Memory use", sort, onSort: () => onSort(nextSort(sort)) },
      "Limit",
    ]}
  >
    {sortApps(apps, sort).map((app) => {
      const health = HEALTH[appHealth(app)];
      const pressured = app.nodes.some((node) => node.celld?.pressured);
      const shedding = app.nodes.find((node) => node.celld?.shedding)?.celld?.shedding;
      return (
        <button
          type="button"
          role="row"
          key={app.name}
          onClick={() => onSelect(app.name)}
          className={cn(
            appColumns,
            "h-14 w-full cursor-pointer border-t border-black/40 text-left text-[14px] transition-colors hover:bg-white/2",
          )}
        >
          <span role="cell" className="flex items-center gap-2.5 px-5 font-[550]">
            <StatusDot tone={health.tone} />
            {app.name}
          </span>
          <span role="cell" className="flex items-center px-5">
            <Tag tone={health.tone}>{health.label}</Tag>
          </span>
          <span role="cell" className="flex items-center px-5 font-mono text-[12px] text-white/70">
            {version(app.version)}
          </span>
          <span role="cell" className="flex items-center gap-1 px-5">
            <span className="font-[550] tabular-nums">{healthyNodes(app)}</span>
            <span className="text-white/50">/ {app.nodes.length} healthy</span>
          </span>
          <span role="cell" className="flex items-center gap-2 px-5 tabular-nums">
            {percent(memoryUse(app))}
            <PressureTags pressured={pressured} shedding={shedding} />
          </span>
          <span role="cell" className="flex items-center px-5 text-white/60 tabular-nums">
            {app.memoryMb ? `${app.memoryMb} MiB` : "auto"}
          </span>
        </button>
      );
    })}
  </TableFrame>
);

type DetailTab = "overview" | "nodes" | "json";

const JsonPanel = ({ label, value }: { label: string; value: unknown }) => (
  <div className="flex min-w-0 flex-col gap-2">
    <h2 className="text-[14px] font-[550] text-white/70">{label}</h2>
    <pre className="overflow-x-auto rounded-[12px] bg-card p-4 font-mono text-[12px] text-white/80 shadow-card">
      <code>{JSON.stringify(value, null, 2)}</code>
    </pre>
  </div>
);

const AppJson = ({ app }: { app: AppStatus }) => {
  const workers = useAppWorkers(app);
  const notice = configNotice(workers, {
    loading: "Loading committed config…",
    failed: "Couldn't read committed config",
    none: "No committed config for this App.",
  });
  return (
    <div className="flex min-w-0 flex-col gap-5">
      <JsonPanel label="App status" value={app} />
      {notice ? (
        <p className={cn("text-[14px]", notice.failed ? "text-err" : "text-white/40")}>
          {notice.text}
        </p>
      ) : (
        <JsonPanel label="Committed config" value={workers.data} />
      )}
    </div>
  );
};

const Row = ({ label, children }: { label: string; children: ReactNode }) => (
  <div className="flex items-center justify-between gap-6 px-5 py-3.5 text-[14px]">
    <span className="text-white/50">{label}</span>
    <span className="text-right text-white/90">{children}</span>
  </div>
);

const AppOverview = ({ app }: { app: AppStatus }) => {
  const search = useSearch({ from: "/" });
  const navigate = useNavigate({ from: "/" });
  const workers = useAppWorkers(app);
  return (
    <div className="flex flex-col gap-5">
      {app.cleanupError && (
        <div className="rounded-[12px] bg-err/5 px-5 py-4 shadow-frame">
          <div className="flex items-center gap-2 text-[14px] text-err">
            <TriangleAlert className="size-4" /> Cleanup failed, retrying in{" "}
            {duration((app.cleanupRetryRemainingMs ?? 0) / 1000)}
          </div>
          <pre className="mt-2 font-mono text-[12px] whitespace-pre-wrap text-white/60">
            {app.cleanupError}
          </pre>
        </div>
      )}
      <WorkerOverview
        app={app}
        workers={workers}
        worker={search.worker}
        onSelectWorker={(worker) =>
          navigate({ search: (prev) => ({ ...prev, worker }), replace: true })
        }
      />
      <AppLogs target={logTarget(app.name, workers, search.worker)} />
      <AppFacts app={app} />
    </div>
  );
};

/**
 * An App's memory per Node: its explicit limit, else the automatic share its
 * Node started with.
 */
const memoryPerNode = (app: AppStatus): string => {
  if (app.memoryMb) return `${app.memoryMb} MiB`;
  const share = app.nodes[0]?.memoryMb;
  return share ? `${share} MiB (automatic share)` : "Automatic share";
};

/**
 * The App Overview's facts: Version, convergence and limits.
 */
export const AppFacts = ({ app }: { app: AppStatus }) => (
  <div className="max-w-3xl divide-y divide-black/40 rounded-[12px] bg-card shadow-card">
    <Row label="Version">
      <span className="font-mono text-[13px]">{version(app.version)}</span>
    </Row>
    <Row label="Converged">
      <ConvergedTag converged={app.converged} />
    </Row>
    <Row label="Memory per Node">{memoryPerNode(app)}</Row>
    <Row label="Placement weight">{app.placementWeight ?? "Default"}</Row>
  </div>
);

/**
 * A memory bar's fill: red while celld sheds, amber while it's pressured.
 */
const memoryFill = (celld: NodeView["celld"]): string =>
  celld?.shedding ? "bg-err" : celld?.pressured ? "bg-warn" : "bg-ok";

/**
 * A Node's in-use memory drawn over its RSS, each a meter against the Node's
 * ceiling, or nothing without a ceiling or either figure. A meter stops at
 * the ceiling; its text still says how far past it the Node is.
 */
const MemoryBar = ({ node }: { node: NodeView }) => {
  const ceilingMb = node.memoryMb;
  const ceiling = ceilingBytes(ceilingMb);
  const fill = memoryFill(node.celld);
  const figures = [
    { label: "In use", value: node.celld?.inUseBytes, fill: cn("z-10", fill) },
    { label: "RSS", value: node.celld?.rssBytes, fill: cn("opacity-30", fill) },
  ].flatMap(({ value, ...figure }) =>
    value === null || value === undefined ? [] : [{ ...figure, value }],
  );
  if (ceilingMb === null || ceiling === null || figures.length === 0) return null;
  return (
    <div className="relative h-1.5 overflow-hidden rounded-full bg-white/5">
      {figures.map(({ label, value, fill }) => (
        <div
          key={label}
          role="meter"
          aria-label={label}
          aria-valuemin={0}
          aria-valuemax={ceilingMb}
          aria-valuenow={Math.min(Math.round(value / (1024 * 1024)), ceilingMb)}
          aria-valuetext={ofCeiling(value, ceilingMb)}
          className={cn("absolute inset-y-0 left-0 rounded-full", fill)}
          style={{ width: `${Math.min(value / ceiling, 1) * 100}%` }}
        />
      ))}
    </div>
  );
};

/**
 * One Node: its health, memory against its ceiling as a bar and figures, CPU,
 * celld's pressure and shedding, and the cells and requests still warming up.
 */
export const NodeCard = ({ node }: { node: NodeView }) => {
  const health = NODE_HEALTH[nodeHealth(node)];
  const celld = node.celld;
  return (
    <div className="flex flex-col gap-3 rounded-[12px] bg-card p-4 shadow-card">
      <div className="flex items-center gap-2.5">
        <StatusDot tone={health.tone} />
        <span className="font-[550]">{node.name}</span>
        <span className="ml-auto flex items-center gap-2">
          <PressureTags pressured={celld?.pressured} shedding={celld?.shedding} />
          <Tag tone={health.tone}>{health.label}</Tag>
        </span>
      </div>
      <MemoryBar node={node} />
      <div className="grid grid-cols-3 gap-px overflow-hidden rounded-[8px] bg-black/40 text-[12px]">
        {[
          ["Uptime", duration(node.uptimeSeconds)],
          ["Ceiling", bytes(ceilingBytes(node.memoryMb))],
          ["CPU", cpu(celld?.cpuPercent)],
          ["In use", ofCeiling(celld?.inUseBytes, node.memoryMb)],
          ["RSS", ofCeiling(celld?.rssBytes, node.memoryMb)],
          ["Cells", celld?.ownedCells ?? "—"],
          ["Restoring", celld?.restoring ?? "—"],
          ["Activating", celld?.activating ?? "—"],
          ["Capacity waits", celld?.capacityWaiting ?? "—"],
          ["Restarts", node.restarts],
          ["PID", node.pid],
          ["Serves", version(celld?.version)],
        ].map(([label, value]) => (
          <div key={label} className="flex flex-col gap-0.5 bg-raise px-3 py-2">
            <span className="text-white/40">{label}</span>
            <span className="truncate font-mono text-white/90">{value}</span>
          </div>
        ))}
      </div>
      <HydrationPanel cells={celld?.hydration ?? []} />
      {(node.error || node.celld?.error) && (
        <p className="font-mono text-[12px] text-err">{node.error ?? node.celld?.error}</p>
      )}
      {node.backoff && (
        <p className="text-[12px] text-warn">
          Restarting in {duration(node.backoff.remainingMs / 1000)} of a{" "}
          {duration(node.backoff.delayMs / 1000)} backoff
        </p>
      )}
    </div>
  );
};

const AppNodes = ({ app }: { app: AppStatus }) => (
  <div className="grid grid-cols-1 gap-3 lg:grid-cols-2">
    {app.nodes.length === 0 && <p className="text-[14px] text-white/40">No Nodes.</p>}
    {app.nodes.map((node) => (
      <NodeCard key={node.id} node={node} />
    ))}
  </div>
);

const AppDetail = ({ app }: { app: AppStatus }) => {
  const [tab, setTab] = useState<DetailTab>("overview");
  return (
    <div className="flex animate-fade-in flex-col gap-5">
      <SegmentedTabs
        label="App sections"
        value={tab}
        onChange={setTab}
        items={[
          { value: "overview", label: "Overview" },
          { value: "nodes", label: `Nodes (${app.nodes.length})` },
          { value: "json", label: "JSON" },
        ]}
      />
      {tab === "overview" && <AppOverview app={app} />}
      {tab === "nodes" && <AppNodes app={app} />}
      {tab === "json" && <AppJson app={app} />}
    </div>
  );
};
