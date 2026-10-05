// PROTOTYPE variant B: an operations wall. No navigation at all; every Node
// is a tile, grouped in a lane per App, with a health strip on top and a
// derived event feed (workflow-editor's node-panel log rows) down the side.
import { useState } from "react";
import { bytes, duration, version } from "../format.ts";
import { appHealth, nodeHealth, type AppStatus, type NodeView, type Status } from "../status.ts";
import { cn, Divider, HEALTH, NODE_HEALTH, StatusDot, Tag, type Tone } from "../ui/ui.tsx";
import type { VariantProps } from "./console-prototype.tsx";

const strip: Record<Tone, string> = {
  green: "bg-ok",
  red: "bg-err",
  amber: "bg-warn",
  violet: "bg-violet",
  cyan: "bg-info",
  neutral: "bg-white/20",
};

/**
 * Variant B: the Node wall.
 */
export const VariantB = ({ status, selected, onSelect, updatedAt }: VariantProps) => {
  const nodes = status.apps.flatMap((app) => app.nodes.map((node) => ({ app, node })));
  const [filter, setFilter] = useState<"all" | "attention">("all");
  const apps =
    filter === "all" ? status.apps : status.apps.filter((app) => appHealth(app) !== "healthy");

  return (
    <div className="flex h-dvh flex-col bg-canvas">
      <header className="flex shrink-0 flex-col gap-3 px-6 pt-5 pb-4">
        <div className="flex items-baseline gap-4">
          <h1 className="font-display text-[24px] font-medium tracking-[-0.2px]">Organism</h1>
          <span className="font-mono text-[13px] text-white/40">{status.id}</span>
          <span className="ml-auto text-[12px] text-white/40 tabular-nums">
            {new Date(updatedAt).toLocaleTimeString()}
          </span>
        </div>
        <div className="flex h-2 gap-0.5 overflow-hidden rounded-full bg-well shadow-well">
          {nodes.map(({ app, node }) => (
            <button
              type="button"
              key={node.id}
              title={`${node.name} · ${NODE_HEALTH[nodeHealth(node)].label}`}
              onClick={() => onSelect(app.name)}
              className={cn("flex-1 cursor-pointer", strip[NODE_HEALTH[nodeHealth(node)].tone])}
            />
          ))}
        </div>
        <div className="flex items-center gap-4 text-[13px] text-white/60">
          {(["healthy", "starting", "backoff", "exited", "unreachable"] as const).map((key) => {
            const count = nodes.filter(({ node }) => nodeHealth(node) === key).length;
            if (count === 0) return null;
            return (
              <span key={key} className="flex items-center gap-2">
                <StatusDot tone={NODE_HEALTH[key].tone} />
                <span className="font-[550] text-white tabular-nums">{count}</span>
                {NODE_HEALTH[key].label}
              </span>
            );
          })}
          <span className="ml-auto flex gap-1">
            {(["all", "attention"] as const).map((key) => (
              <button
                type="button"
                key={key}
                onClick={() => setFilter(key)}
                className={cn(
                  "cursor-pointer rounded-[8px] px-2.5 py-1 text-[12px] capitalize",
                  filter === key
                    ? "bg-field text-white shadow-surface"
                    : "text-white/40 hover:text-white/70",
                )}
              >
                {key === "all" ? "All Apps" : "Needs attention"}
              </button>
            ))}
          </span>
        </div>
      </header>
      <Divider />
      <div className="flex min-h-0 flex-1">
        <main className="min-w-0 flex-1 overflow-y-auto px-6 py-5">
          <div className="flex flex-col gap-6 pb-20">
            {apps.map((app) => (
              <Lane
                key={app.name}
                app={app}
                status={status}
                selected={selected === app.name}
                onSelect={() => onSelect(selected === app.name ? undefined : app.name)}
              />
            ))}
          </div>
        </main>
        <aside className="hidden w-[360px] shrink-0 flex-col bg-panel shadow-frame lg:flex">
          <div className="flex h-12 items-center px-4 text-[14px] font-[550]">
            Events
            {selected && (
              <Tag tone="neutral" className="ml-2">
                {selected}
              </Tag>
            )}
          </div>
          <Divider />
          <ol className="min-h-0 flex-1 overflow-y-auto px-2 py-2">
            {events(status)
              .filter((event) => !selected || event.app === selected)
              .map((event, index) => (
                <li
                  key={index}
                  className="flex gap-3 rounded-[8px] px-2 py-2 text-[13px] hover:bg-white/3"
                >
                  <span className="pt-1.5">
                    <StatusDot tone={event.tone} />
                  </span>
                  <span className="flex min-w-0 flex-col gap-0.5">
                    <span className="text-white/90">{event.title}</span>
                    {event.detail && (
                      <span className="font-mono text-[11px] break-words text-white/40">
                        {event.detail}
                      </span>
                    )}
                  </span>
                </li>
              ))}
          </ol>
        </aside>
      </div>
    </div>
  );
};

const Lane = ({
  app,
  status,
  selected,
  onSelect,
}: {
  app: AppStatus;
  status: Status;
  selected: boolean;
  onSelect: () => void;
}) => {
  const health = HEALTH[appHealth(app)];
  const shadowed = app.hosts.filter((host) =>
    status.hostConflicts.some((c) => c.host === host && c.winner !== app.name),
  );
  return (
    <section className="flex flex-col gap-3">
      <button
        type="button"
        onClick={onSelect}
        className="flex cursor-pointer items-center gap-3 text-left"
      >
        <span className={cn("h-5 w-0.5 rounded-full", selected ? "bg-white" : "bg-white/10")} />
        <span className="text-[15px] font-[550]">{app.name}</span>
        <Tag tone={health.tone}>{health.label}</Tag>
        <span className="font-mono text-[12px] text-white/40">{version(app.version)}</span>
        {shadowed.length > 0 && <Tag tone="amber">Host shadowed</Tag>}
        <span className="ml-auto truncate font-mono text-[12px] text-white/30">
          {app.hosts.join("  ")}
        </span>
      </button>
      {app.nodes.length === 0 ? (
        <div className="ml-3.5 rounded-[12px] border border-dashed border-white/10 px-4 py-6 text-[13px] text-white/40">
          {app.deleting ? `Deleting · ${app.cleanupError ?? "cleaning up Prefix"}` : "No Nodes"}
        </div>
      ) : (
        <div className="ml-3.5 grid grid-cols-[repeat(auto-fill,minmax(200px,1fr))] gap-2.5">
          {app.nodes.map((node) => (
            <Tile key={node.id} node={node} app={app} />
          ))}
        </div>
      )}
    </section>
  );
};

const Tile = ({ node, app }: { node: NodeView; app: AppStatus }) => {
  const health = NODE_HEALTH[nodeHealth(node)];
  const limit = (node.memoryMb ?? 512) * 1024 * 1024;
  const rss = node.celld?.rssBytes ?? 0;
  const stale = node.celld?.version && node.celld.version !== app.version;
  return (
    <div
      className={cn(
        "flex flex-col gap-3 rounded-[12px] bg-card p-3.5 shadow-card",
        health.tone === "red" && "bg-err/4",
        health.tone === "amber" && "bg-warn/4",
      )}
    >
      <div className="flex items-center gap-2">
        <StatusDot tone={health.tone} live />
        <span className="truncate text-[13px] font-[550]">{node.name}</span>
        <span className="ml-auto text-[11px] text-white/40">{health.label}</span>
      </div>
      {node.backoff ? (
        <div className="flex flex-col gap-1.5">
          <div className="h-1 overflow-hidden rounded-full bg-black/40">
            <div
              className="h-full rounded-full bg-warn"
              style={{ width: `${(1 - node.backoff.remainingMs / node.backoff.delayMs) * 100}%` }}
            />
          </div>
          <span className="text-[11px] text-warn">
            restart in {duration(node.backoff.remainingMs / 1000)} · exit {node.exitCode} ·{" "}
            {node.restarts} restarts
          </span>
        </div>
      ) : (
        <div className="flex flex-col gap-1.5">
          <div className="h-1 overflow-hidden rounded-full bg-black/40">
            <div
              className={cn("h-full rounded-full", rss / limit > 0.85 ? "bg-err" : "bg-lilac")}
              style={{ width: `${Math.min(100, (rss / limit) * 100)}%` }}
            />
          </div>
          <div className="flex justify-between text-[11px] text-white/50 tabular-nums">
            <span>
              {bytes(rss)} / {node.memoryMb ?? "auto"} MB
            </span>
            <span>{node.celld?.ownedCells ?? "—"} cells</span>
          </div>
        </div>
      )}
      <div className="flex items-center justify-between text-[11px] text-white/40">
        <span>up {duration(node.uptimeSeconds)}</span>
        <span className={cn("font-mono", stale && "text-violet")}>
          {stale ? `on ${node.celld!.version}` : version(node.celld?.version)}
        </span>
      </div>
    </div>
  );
};

type Event = { app: string; tone: Tone; title: string; detail: string | undefined };

/**
 * Status has no history, so the feed is derived from what currently needs
 * attention: one row per notable condition.
 */
const events = (status: Status): Event[] => {
  const out: Event[] = [];
  for (const conflict of status.hostConflicts) {
    for (const app of conflict.apps) {
      out.push({
        app,
        tone: "amber",
        title: `${conflict.host} routed to ${conflict.winner}`,
        detail: `claimed by ${conflict.apps.join(", ")}`,
      });
    }
  }
  for (const app of status.apps) {
    if (app.cleanupError) {
      out.push({
        app: app.name,
        tone: "red",
        title: `${app.name} cleanup failed`,
        detail: app.cleanupError,
      });
    }
    if (app.version === null) {
      out.push({
        app: app.name,
        tone: "cyan",
        title: `${app.name} has no Version yet`,
        detail: undefined,
      });
    } else if (!app.converged && !app.deleting) {
      out.push({
        app: app.name,
        tone: "violet",
        title: `${app.name} converging on ${app.version}`,
        detail: undefined,
      });
    }
    for (const node of app.nodes) {
      if (node.backoff) {
        out.push({
          app: app.name,
          tone: "amber",
          title: `${node.name} waiting out a ${duration(node.backoff.delayMs / 1000)} backoff`,
          detail: node.error ?? undefined,
        });
      }
      if (node.celld?.error) {
        out.push({
          app: app.name,
          tone: "red",
          title: `${node.name} unreachable`,
          detail: node.celld.error,
        });
      }
    }
  }
  return out;
};
