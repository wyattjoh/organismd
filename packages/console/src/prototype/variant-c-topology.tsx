// PROTOTYPE variant C: the workflow canvas turned into a routing map. Hosts,
// Apps and Nodes are three columns of cards on a dot grid, joined by edges
// that show where Ingress actually sends traffic; an inspector docks right.
import { Globe, X } from "lucide-react";
import { bytes, duration, version } from "../format.ts";
import { appHealth, nodeHealth, type AppStatus, type Status } from "../status.ts";
import { Button, cn, Divider, HEALTH, NODE_HEALTH, StatusDot, Tag } from "../ui/ui.tsx";
import type { VariantProps } from "./console-prototype.tsx";

const ROW = 56;
const CARD_H = 44;
const COL = { host: 40, app: 380, node: 720 };
const WIDTH = { host: 240, app: 240, node: 220 };
const TOP = 72;

type Box = { x: number; y: number };

/**
 * Lays the three columns out in App order: each App's block is as tall as
 * the larger of its unplaced Hosts and its Nodes.
 */
const layout = (status: Status) => {
  const hosts = new Map<string, Box>();
  const apps = new Map<string, Box>();
  const nodes = new Map<string, Box>();
  let y = TOP;
  for (const app of status.apps) {
    const fresh = app.hosts.filter((host) => !hosts.has(host));
    const rows = Math.max(1, fresh.length, app.nodes.length);
    const block = rows * ROW;
    fresh.forEach((host, index) => hosts.set(host, { x: COL.host, y: y + index * ROW }));
    apps.set(app.name, { x: COL.app, y: y + (block - ROW) / 2 });
    app.nodes.forEach((node, index) => nodes.set(node.id, { x: COL.node, y: y + index * ROW }));
    y += block + 24;
  }
  return { hosts, apps, nodes, height: y + 80 };
};

const curve = (from: Box, fromWidth: number, to: Box) => {
  const x1 = from.x + fromWidth;
  const y1 = from.y + CARD_H / 2;
  const x2 = to.x;
  const y2 = to.y + CARD_H / 2;
  const mid = (x1 + x2) / 2;
  return `M ${x1} ${y1} C ${mid} ${y1}, ${mid} ${y2}, ${x2} ${y2}`;
};

/**
 * Variant C: the topology canvas.
 */
export const VariantC = ({ status, selected, onSelect }: VariantProps) => {
  const { hosts, apps, nodes, height } = layout(status);
  const app = status.apps.find((candidate) => candidate.name === selected);
  const dim = (name: string) => selected !== undefined && selected !== name;

  return (
    <div className="flex h-dvh bg-canvas">
      <div className="relative min-w-0 flex-1 overflow-auto bg-[radial-gradient(rgb(255_255_255/0.06)_1px,transparent_1px)] [background-size:20px_20px]">
        <div className="relative" style={{ width: COL.node + WIDTH.node + 60, height }}>
          {(
            [
              ["Hosts", COL.host],
              ["Apps", COL.app],
              ["Nodes", COL.node],
            ] as const
          ).map(([label, x]) => (
            <span
              key={label}
              className="absolute top-6 text-[12px] font-[550] tracking-wide text-white/30 uppercase"
              style={{ left: x }}
            >
              {label}
            </span>
          ))}

          <svg className="pointer-events-none absolute inset-0" width="100%" height={height}>
            {status.apps.flatMap((a) =>
              a.hosts.map((host) => {
                const conflict = status.hostConflicts.find((c) => c.host === host);
                const routed = !conflict || conflict.winner === a.name;
                return (
                  <path
                    key={`${host}-${a.name}`}
                    d={curve(hosts.get(host)!, WIDTH.host, apps.get(a.name)!)}
                    fill="none"
                    strokeWidth={routed ? 1.5 : 1.25}
                    strokeDasharray={routed ? undefined : "4 4"}
                    className={cn(
                      routed ? "stroke-white/25" : "animate-dash-flow stroke-warn/70",
                      dim(a.name) && "opacity-20",
                    )}
                  />
                );
              }),
            )}
            {status.apps.flatMap((a) =>
              a.nodes.map((node) => {
                const tone = NODE_HEALTH[nodeHealth(node)].tone;
                return (
                  <path
                    key={node.id}
                    d={curve(apps.get(a.name)!, WIDTH.app, nodes.get(node.id)!)}
                    fill="none"
                    strokeWidth={1.25}
                    strokeDasharray={tone === "green" ? undefined : "3 5"}
                    className={cn(
                      tone === "green"
                        ? "stroke-white/15"
                        : tone === "amber"
                          ? "stroke-warn/60"
                          : tone === "red"
                            ? "stroke-err/60"
                            : "stroke-violet/60",
                      dim(a.name) && "opacity-20",
                    )}
                  />
                );
              }),
            )}
          </svg>

          {[...hosts].map(([host, box]) => {
            const conflict = status.hostConflicts.find((c) => c.host === host);
            const owner = conflict?.winner ?? status.apps.find((a) => a.hosts.includes(host))!.name;
            return (
              <div
                key={host}
                className={cn(
                  "absolute flex items-center gap-2 rounded-[10px] bg-raise px-3 text-[12px] shadow-raised transition-opacity",
                  conflict && "ring-1 ring-warn/40",
                  dim(owner) && "opacity-30",
                )}
                style={{ left: box.x, top: box.y, width: WIDTH.host, height: CARD_H }}
              >
                <Globe className="size-3.5 shrink-0 text-white/40" />
                <span className="truncate font-mono">{host}</span>
                {conflict && (
                  <Tag tone="amber" className="ml-auto">
                    {conflict.apps.length}×
                  </Tag>
                )}
              </div>
            );
          })}

          {status.apps.map((a) => {
            const box = apps.get(a.name)!;
            const health = HEALTH[appHealth(a)];
            return (
              <button
                type="button"
                key={a.name}
                onClick={() => onSelect(selected === a.name ? undefined : a.name)}
                className={cn(
                  "absolute flex cursor-pointer items-center gap-2.5 rounded-[10px] bg-linear-to-t from-field via-field to-field-top px-3 text-left shadow-raised transition-[opacity,box-shadow]",
                  selected === a.name && "ring-2 ring-violet/70",
                  dim(a.name) && "opacity-30",
                  a.deleting && "border border-dashed border-white/15 bg-none",
                )}
                style={{ left: box.x, top: box.y, width: WIDTH.app, height: CARD_H }}
              >
                <StatusDot tone={health.tone} live={health.tone !== "green"} />
                <span className="truncate text-[13px] font-[550]">{a.name}</span>
                <Tag tone={health.tone} className="ml-auto">
                  {health.label}
                </Tag>
              </button>
            );
          })}

          {status.apps.flatMap((a) =>
            a.nodes.map((node) => {
              const box = nodes.get(node.id)!;
              const health = NODE_HEALTH[nodeHealth(node)];
              return (
                <div
                  key={node.id}
                  className={cn(
                    "absolute flex items-center gap-2 rounded-[10px] bg-card px-3 text-[12px] shadow-card transition-opacity",
                    dim(a.name) && "opacity-30",
                  )}
                  style={{ left: box.x, top: box.y, width: WIDTH.node, height: CARD_H }}
                >
                  <StatusDot tone={health.tone} />
                  <span className="truncate">{node.name}</span>
                  <span className="ml-auto font-mono text-[11px] text-white/40">
                    {node.backoff
                      ? `↻ ${duration(node.backoff.remainingMs / 1000)}`
                      : bytes(node.celld?.rssBytes)}
                  </span>
                </div>
              );
            }),
          )}
        </div>
      </div>

      {app && <Inspector app={app} status={status} onClose={() => onSelect(undefined)} />}
    </div>
  );
};

const Inspector = ({
  app,
  status,
  onClose,
}: {
  app: AppStatus;
  status: Status;
  onClose: () => void;
}) => {
  const health = HEALTH[appHealth(app)];
  return (
    <aside className="flex w-[380px] shrink-0 animate-fade-in flex-col bg-panel shadow-frame">
      <div className="flex h-14 items-center gap-2.5 px-4">
        <StatusDot tone={health.tone} live />
        <span className="text-[15px] font-[550]">{app.name}</span>
        <Tag tone={health.tone}>{health.label}</Tag>
        <Button
          variant="ghost"
          size="icon"
          aria-label="Close"
          className="ml-auto"
          onClick={onClose}
        >
          <X className="size-4 text-white/60" />
        </Button>
      </div>
      <Divider />
      <div className="flex min-h-0 flex-1 flex-col gap-5 overflow-y-auto p-4 pb-20 text-[13px]">
        <dl className="grid grid-cols-[auto_1fr] gap-x-4 gap-y-2.5">
          <dt className="text-white/40">Version</dt>
          <dd className="font-mono">{version(app.version)}</dd>
          <dt className="text-white/40">Converged</dt>
          <dd>{app.converged ? "Yes" : "No"}</dd>
          <dt className="text-white/40">Memory</dt>
          <dd>{app.memoryMb ? `${app.memoryMb} MB per Node` : "Automatic share"}</dd>
          <dt className="text-white/40">Placement</dt>
          <dd>{app.placementWeight ?? "Default"}</dd>
        </dl>
        {app.cleanupError && (
          <div className="rounded-[10px] bg-err/5 p-3 shadow-frame">
            <p className="text-err">
              Cleanup retry in {duration((app.cleanupRetryRemainingMs ?? 0) / 1000)}
            </p>
            <p className="mt-1 font-mono text-[11px] text-white/50">{app.cleanupError}</p>
          </div>
        )}
        <section className="flex flex-col gap-2">
          <h3 className="text-[12px] font-[550] text-white/40 uppercase">Hosts</h3>
          {app.hosts.length === 0 && <p className="text-white/40">None</p>}
          {app.hosts.map((host) => {
            const conflict = status.hostConflicts.find((c) => c.host === host);
            return (
              <div key={host} className="flex items-center gap-2">
                <span className="font-mono">{host}</span>
                {conflict && (
                  <Tag tone={conflict.winner === app.name ? "green" : "amber"} className="ml-auto">
                    {conflict.winner === app.name ? "wins" : `→ ${conflict.winner}`}
                  </Tag>
                )}
              </div>
            );
          })}
        </section>
        <section className="flex flex-col gap-2">
          <h3 className="text-[12px] font-[550] text-white/40 uppercase">Nodes</h3>
          {app.nodes.map((node) => {
            const health = NODE_HEALTH[nodeHealth(node)];
            return (
              <div
                key={node.id}
                className="flex flex-col gap-1 rounded-[10px] bg-card p-3 shadow-card"
              >
                <div className="flex items-center gap-2">
                  <StatusDot tone={health.tone} />
                  <span className="font-[550]">{node.name}</span>
                  <span className="ml-auto text-[11px] text-white/40">{health.label}</span>
                </div>
                <div className="flex gap-3 font-mono text-[11px] text-white/50">
                  <span>pid {node.pid}</span>
                  <span>:{node.publicPort}</span>
                  <span>up {duration(node.uptimeSeconds)}</span>
                  <span>{node.celld?.ownedCells ?? "—"} cells</span>
                </div>
                {(node.error || node.celld?.error) && (
                  <p className="font-mono text-[11px] text-err">
                    {node.error ?? node.celld?.error}
                  </p>
                )}
              </div>
            );
          })}
        </section>
      </div>
    </aside>
  );
};
