// The console: workflow-editor's own shell. Icon rail, rounded main panel
// with breadcrumb topbar, stat cards, an Apps table, and an App detail with
// segmented tabs, its Overview tab opening on a wired strip of the App's
// committed bindings.
import { Boxes, Cpu, Globe, LayoutGrid, Layers, Server, TriangleAlert } from "lucide-react";
import { useNavigate, useSearch } from "@tanstack/react-router";
import { Tooltip } from "radix-ui";
import { useState, type ReactNode } from "react";
import { bytes, duration, version } from "./format.ts";
import { appHealth, nodeHealth, type AppStatus, type Status } from "./status.ts";
import {
  Button,
  cn,
  Divider,
  HEALTH,
  NODE_HEALTH,
  SegmentedTabs,
  StatCard,
  StatusDot,
  Tag,
} from "./ui/ui.tsx";
import { BindingsStrip } from "./bindings-strip.tsx";
import { useAppConfig, useStatus } from "./data.ts";

type Section = "overview" | "apps" | "hosts";

const RAIL: { section: Section; label: string; Icon: typeof Boxes }[] = [
  { section: "overview", label: "Overview", Icon: LayoutGrid },
  { section: "apps", label: "Apps", Icon: Boxes },
  { section: "hosts", label: "Hosts", Icon: Globe },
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
      onSelect={(app) => navigate({ search: { app }, replace: true })}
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
            {app ? (
              <>
                <Button variant="crumb" size="crumb" onClick={() => onSelect(undefined)}>
                  Apps
                </Button>
                <span className="text-ink/20">/</span>
                <span className="text-[14px] font-[550] text-ink/90">{app.name}</span>
                <Tag tone={HEALTH[appHealth(app)].tone}>{HEALTH[appHealth(app)].label}</Tag>
              </>
            ) : (
              <span className="font-mono text-[13px] text-ink/90">{status.id}</span>
            )}
            <span className="ml-auto flex items-center gap-3 text-[12px] text-white/40">
              <StatusDot tone={connected ? "green" : "amber"} live={connected} />
              {connected ? "Live" : "Reconnecting"} · updated{" "}
              {new Date(updatedAt).toLocaleTimeString()}
              <Tag tone="neutral">Read-only</Tag>
            </span>
          </header>
          <Divider />
          <div className="min-h-0 flex-1 overflow-y-auto p-5">
            <div className="mx-auto w-full max-w-[1200px]">
              {app ? (
                <AppDetail app={app} status={status} />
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
  const nodes = status.apps.flatMap((app) => app.nodes);
  const healthy = nodes.filter((node) => node.healthy).length;
  const converged = status.apps.filter((app) => app.converged).length;

  return (
    <div className="flex animate-fade-in flex-col gap-5">
      {section === "overview" && (
        <div className="grid grid-cols-1 gap-3 sm:grid-cols-2 xl:grid-cols-4">
          <StatCard icon={<Boxes className="size-5" />} label="Apps" value={status.apps.length} />
          <StatCard
            icon={<Server className="size-5" />}
            label="Healthy Nodes"
            value={healthy}
            unit={`/${nodes.length}`}
          />
          <StatCard
            icon={<Cpu className="size-5" />}
            label="Converged"
            value={converged}
            unit={`/${status.apps.length}`}
          />
          <StatCard
            icon={<Globe className="size-5" />}
            label="Host conflicts"
            value={status.hostConflicts.length}
          />
        </div>
      )}
      {(section === "overview" || section === "hosts") && status.hostConflicts.length > 0 && (
        <div className="flex flex-col gap-2">
          {status.hostConflicts.map((conflict) => (
            <div
              key={conflict.host}
              className="flex items-center gap-3 rounded-[12px] bg-warn/5 px-4 py-3 text-[14px] shadow-frame"
            >
              <TriangleAlert className="size-4 text-warn" />
              <span className="font-mono text-white/90">{conflict.host}</span>
              <span className="text-white/50">claimed by</span>
              {conflict.apps.map((name) => (
                <Tag key={name} tone={name === conflict.winner ? "green" : "neutral"}>
                  {name}
                  {name === conflict.winner ? " · routed" : ""}
                </Tag>
              ))}
            </div>
          ))}
        </div>
      )}
      {section === "hosts" ? (
        <HostsTable status={status} />
      ) : (
        <AppsTable status={status} onSelect={onSelect} />
      )}
    </div>
  );
};

const appColumns =
  "grid grid-cols-[minmax(180px,1.2fr)_minmax(220px,1.6fr)_minmax(120px,0.8fr)_minmax(120px,0.8fr)_minmax(140px,1fr)_minmax(100px,0.6fr)]";

const TableFrame = ({
  label,
  head,
  children,
}: {
  label: string;
  head: string[];
  children: ReactNode;
}) => (
  <div className="relative overflow-x-auto rounded-[12px] shadow-frame">
    <div role="table" aria-label={label} className="min-w-[900px] bg-panel">
      <div role="row" className={cn(appColumns, "h-11 bg-header")}>
        {head.map((column) => (
          <span
            key={column}
            role="columnheader"
            className="flex items-center px-5 text-[14px] text-white/50 text-etched"
          >
            {column}
          </span>
        ))}
      </div>
      {children}
    </div>
  </div>
);

const AppsTable = ({ status, onSelect }: { status: Status; onSelect: (app: string) => void }) => (
  <TableFrame label="Apps" head={["App", "Hosts", "Status", "Version", "Nodes", "Memory"]}>
    {status.apps.map((app) => {
      const health = HEALTH[appHealth(app)];
      const healthy = app.nodes.filter((node) => node.healthy).length;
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
            <StatusDot
              tone={health.tone}
              live={health.tone !== "green" && health.tone !== "neutral"}
            />
            {app.name}
          </span>
          <span
            role="cell"
            className="flex items-center gap-1.5 truncate px-5 font-mono text-[12px] text-white/60"
          >
            {app.hosts.length === 0 ? "—" : app.hosts.join(", ")}
          </span>
          <span role="cell" className="flex items-center px-5">
            <Tag tone={health.tone}>{health.label}</Tag>
          </span>
          <span role="cell" className="flex items-center px-5 font-mono text-[12px] text-white/70">
            {version(app.version)}
          </span>
          <span role="cell" className="flex items-center gap-1 px-5">
            <span className="font-[550] tabular-nums">{healthy}</span>
            <span className="text-white/50">/ {app.nodes.length} healthy</span>
          </span>
          <span role="cell" className="flex items-center px-5 text-white/60 tabular-nums">
            {app.memoryMb ? `${app.memoryMb} MB` : "auto"}
          </span>
        </button>
      );
    })}
  </TableFrame>
);

const HostsTable = ({ status }: { status: Status }) => {
  const hosts = status.apps.flatMap((app) => app.hosts.map((host) => ({ host, app })));
  return (
    <TableFrame label="Hosts" head={["Host", "App", "Status", "Version", "Routing", ""]}>
      {hosts.map(({ host, app }) => {
        const conflict = status.hostConflicts.find((c) => c.host === host);
        const routed = !conflict || conflict.winner === app.name;
        return (
          <div
            role="row"
            key={`${host}-${app.name}`}
            className={cn(appColumns, "h-12 border-t border-black/40 text-[14px]")}
          >
            <span role="cell" className="flex items-center px-5 font-mono text-[12px]">
              {host}
            </span>
            <span role="cell" className="flex items-center px-5">
              {app.name}
            </span>
            <span role="cell" className="flex items-center px-5">
              <Tag tone={HEALTH[appHealth(app)].tone}>{HEALTH[appHealth(app)].label}</Tag>
            </span>
            <span
              role="cell"
              className="flex items-center px-5 font-mono text-[12px] text-white/60"
            >
              {version(app.version)}
            </span>
            <span role="cell" className="flex items-center px-5">
              <Tag tone={routed ? "green" : "amber"}>{routed ? "Routed" : "Shadowed"}</Tag>
            </span>
            <span />
          </div>
        );
      })}
    </TableFrame>
  );
};

type DetailTab = "overview" | "nodes" | "hosts" | "json";

const JsonPanel = ({ label, value }: { label: string; value: unknown }) => (
  <div className="flex min-w-0 flex-col gap-2">
    <h2 className="text-[14px] font-[550] text-white/70">{label}</h2>
    <pre className="overflow-x-auto rounded-[12px] bg-card p-4 font-mono text-[12px] text-white/80 shadow-card">
      <code>{JSON.stringify(value, null, 2)}</code>
    </pre>
  </div>
);

const AppJson = ({ app }: { app: AppStatus }) => {
  const config = useAppConfig(app.name, app.version);
  return (
    <div className="flex min-w-0 flex-col gap-5">
      <JsonPanel label="App status" value={app} />
      {config.isPending ? (
        <p className="text-[14px] text-white/40">Loading committed config…</p>
      ) : config.isError ? (
        <p className="text-[14px] text-err">
          Couldn't read committed config: {String(config.error)}
        </p>
      ) : config.data === null ? (
        <p className="text-[14px] text-white/40">No committed config for this App.</p>
      ) : (
        <JsonPanel label="Committed config" value={config.data} />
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

const AppDetail = ({ app, status }: { app: AppStatus; status: Status }) => {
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
          { value: "hosts", label: "Hosts" },
          { value: "json", label: "JSON" },
        ]}
      />
      {tab === "overview" && (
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
          <BindingsStrip app={app} />
          <div className="max-w-3xl divide-y divide-black/40 rounded-[12px] bg-card shadow-card">
            <Row label="Version">
              <span className="font-mono text-[13px]">{version(app.version)}</span>
            </Row>
            <Row label="Converged">
              <Tag tone={app.converged ? "green" : "violet"}>{app.converged ? "Yes" : "No"}</Tag>
            </Row>
            <Row label="Memory per Node">
              {app.memoryMb ? `${app.memoryMb} MB` : "Automatic share"}
            </Row>
            <Row label="Placement weight">{app.placementWeight ?? "Default"}</Row>
            <Row label="Hosts">{app.hosts.length}</Row>
          </div>
        </div>
      )}
      {tab === "nodes" && (
        <div className="grid grid-cols-1 gap-3 lg:grid-cols-2">
          {app.nodes.length === 0 && <p className="text-[14px] text-white/40">No Nodes.</p>}
          {app.nodes.map((node) => {
            const health = NODE_HEALTH[nodeHealth(node)];
            return (
              <div
                key={node.id}
                className="flex flex-col gap-3 rounded-[12px] bg-card p-4 shadow-card"
              >
                <div className="flex items-center gap-2.5">
                  <StatusDot tone={health.tone} live={health.tone === "green"} />
                  <span className="font-[550]">{node.name}</span>
                  <Tag tone={health.tone} className="ml-auto">
                    {health.label}
                  </Tag>
                </div>
                <div className="grid grid-cols-3 gap-px overflow-hidden rounded-[8px] bg-black/40 text-[12px]">
                  {[
                    ["Uptime", duration(node.uptimeSeconds)],
                    ["RSS", bytes(node.celld?.rssBytes)],
                    ["Cells", node.celld?.ownedCells ?? "—"],
                    ["Restarts", node.restarts],
                    ["PID", node.pid],
                    ["Serves", version(node.celld?.version)],
                  ].map(([label, value]) => (
                    <div key={label} className="flex flex-col gap-0.5 bg-raise px-3 py-2">
                      <span className="text-white/40">{label}</span>
                      <span className="truncate font-mono text-white/90">{value}</span>
                    </div>
                  ))}
                </div>
                {(node.error || node.celld?.error) && (
                  <p className="font-mono text-[12px] text-err">
                    {node.error ?? node.celld?.error}
                  </p>
                )}
                {node.backoff && (
                  <p className="text-[12px] text-warn">
                    Restarting in {duration(node.backoff.remainingMs / 1000)} of a{" "}
                    {duration(node.backoff.delayMs / 1000)} backoff
                  </p>
                )}
              </div>
            );
          })}
        </div>
      )}
      {tab === "json" && <AppJson app={app} />}
      {tab === "hosts" && (
        <div className="flex flex-col gap-2">
          {app.hosts.length === 0 && (
            <p className="text-[14px] text-white/40">This App claims no Hosts.</p>
          )}
          {app.hosts.map((host) => {
            const conflict = status.hostConflicts.find((c) => c.host === host);
            const routed = !conflict || conflict.winner === app.name;
            return (
              <div
                key={host}
                className="flex items-center gap-3 rounded-[12px] bg-card px-4 py-3 shadow-card"
              >
                <Globe className="size-4 text-white/40" />
                <span className="font-mono text-[13px]">{host}</span>
                <Tag tone={routed ? "green" : "amber"} className="ml-auto">
                  {routed ? "Routed here" : `Routed to ${conflict!.winner}`}
                </Tag>
              </div>
            );
          })}
        </div>
      )}
    </div>
  );
};
