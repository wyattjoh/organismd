// An App's live Node output beneath its Worker overview: the focused
// Worker's lines and the Node's, which no Worker printed and are labelled
// so, in monospace toned by level, following the newest line until the
// viewer scrolls up.
import { useLayoutEffect, useRef } from "react";
import { useAppLogs } from "./data.ts";
import type { LogLine } from "./messages.ts";
import { cn } from "./ui/ui.tsx";

const LEVEL_TONE: Record<LogLine["level"], string> = {
  error: "text-err",
  warn: "text-warn",
  info: "text-white/80",
  log: "text-white/80",
  debug: "text-white/40",
};

// How close to the bottom, in pixels, still counts as following.
const FOLLOW_SLACK = 24;

const time = (ts: number) => new Date(ts).toISOString().slice(11, 23);

/**
 * The lines of an App's logs, or a notice while there are none to show.
 */
export const LogsView = ({ lines }: { lines: readonly LogLine[] | undefined }) => {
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
          className="max-h-96 overflow-auto rounded-[12px] bg-card p-4 font-mono text-[12px] shadow-card"
        >
          {lines.map((line, index) => (
            <div key={index} className="flex gap-3 whitespace-pre">
              <span className="shrink-0 text-white/40">{time(line.ts)}</span>
              <span className="shrink-0 text-white/40">{line.node}</span>
              {line.worker === null && <span className="shrink-0 text-info">Node</span>}
              <span className={cn(LEVEL_TONE[line.level])}>{line.message}</span>
            </div>
          ))}
        </div>
      )}
    </section>
  );
};

/**
 * Follows `app`'s logs live for as long as it is shown: `worker`'s and the
 * Node's, or every line when `worker` is `null`.
 */
export const AppLogs = ({ app, worker }: { app: string; worker: string | null }) => (
  <LogsView lines={useAppLogs(app, worker)} />
);
