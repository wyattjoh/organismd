// An App's live Node output beneath its Worker overview: the focused
// Worker's lines and the Node's, which no Worker printed and are labelled
// so, in monospace toned by level, following the newest line until the
// viewer scrolls up.
import { useLayoutEffect, useRef } from "react";
import type { AppWorkers } from "./config.ts";
import { useAppLogs, type DataState } from "./data.ts";
import type { LogTarget } from "./feed.ts";
import type { LogLine } from "./messages.ts";
import { cn, Tag, type Tone } from "./ui/ui.tsx";
import { focusedWorker } from "./worker-overview.tsx";

// Each level's Tag, and the tone its message takes.
const LEVEL: Record<LogLine["level"], { tone: Tone; label: string; text: string }> = {
  error: { tone: "red", label: "Error", text: "text-err" },
  warn: { tone: "amber", label: "Warn", text: "text-warn" },
  info: { tone: "cyan", label: "Info", text: "text-white/80" },
  log: { tone: "neutral", label: "Log", text: "text-white/80" },
  debug: { tone: "neutral", label: "Debug", text: "text-white/40" },
};

// How close to the bottom, in pixels, still counts as following.
const FOLLOW_SLACK = 24;

const time = (ts: number) => new Date(ts).toISOString().slice(11, 23);

/**
 * The lines of an App's logs, or a notice while there are none to show.
 * `offset` is the position of the first line since the view started over,
 * which keeps each row's key as older lines go.
 */
export const LogsView = ({
  lines,
  offset,
}: {
  lines: readonly LogLine[] | undefined;
  offset: number;
}) => {
  const scroller = useRef<HTMLDivElement>(null);
  const following = useRef(true);
  useLayoutEffect(() => {
    const element = scroller.current;
    if (element === null || !following.current) return;
    element.scrollTop = element.scrollHeight;
  }, [lines]);
  return (
    <section aria-label="Logs" className="flex min-w-0 flex-col gap-2">
      <h2 className="text-[14px] font-[550] text-white/70">Logs</h2>
      {lines === undefined || lines.length === 0 ? (
        <p className="text-[14px] text-white/40">
          {lines === undefined ? "Connecting to logs…" : "No log lines yet."}
        </p>
      ) : (
        <div
          ref={scroller}
          onScroll={(event) => {
            const element = event.currentTarget;
            following.current =
              element.scrollHeight - element.scrollTop - element.clientHeight <= FOLLOW_SLACK;
          }}
          className="flex max-h-96 flex-col gap-1 overflow-auto rounded-[12px] bg-card p-4 font-mono text-[12px] shadow-card"
        >
          {lines.map((line, index) => (
            <div key={offset + index} className="flex items-center gap-3 whitespace-pre">
              <span className="shrink-0 text-white/40">{time(line.ts)}</span>
              <span className="shrink-0 text-white/40">{line.node}</span>
              <Tag tone={LEVEL[line.level].tone}>{LEVEL[line.level].label}</Tag>
              {line.worker === null && <Tag tone="violet">Node</Tag>}
              <span className={cn(LEVEL[line.level].text)}>{line.message}</span>
            </div>
          ))}
        </div>
      )}
    </section>
  );
};

/**
 * What an App's Logs panel follows: nothing yet while its Workers load,
 * then the Worker the Overview focuses (`worker`, else the anchor), or
 * every line when the App has no committed Workers or they failed to load.
 */
export const logTarget = (
  app: string,
  workers: DataState<AppWorkers | null>,
  worker: string | undefined,
): LogTarget | undefined => {
  if (workers.isPending) return undefined;
  const focused = focusedWorker(workers.data?.workers ?? [], worker);
  return { app, worker: focused?.script ?? null };
};

/**
 * Follows `target`'s logs live for as long as it is shown, or nothing yet
 * while it is `undefined`. A new target starts a fresh view, following
 * the newest line again.
 */
export const AppLogs = ({ target }: { target: LogTarget | undefined }) => {
  const logs = useAppLogs(target);
  return (
    <LogsView
      key={target === undefined ? "" : JSON.stringify([target.app, target.worker])}
      lines={logs?.lines}
      offset={logs?.offset ?? 0}
    />
  );
};
