// A Node's cell hydration: each cell it restored paged, how big the restore
// was, how much of it is loaded, and where celld's background fill of it
// stands.
import { Fragment } from "react";
import { bytes, duration, percent } from "./format.ts";
import type { CellHydration, HydrationStatus } from "./status.ts";
import { cn, Tag, type Tone } from "./ui/ui.tsx";

const STATUS: Record<HydrationStatus, { tone: Tone; label: string }> = {
  hydrating: { tone: "cyan", label: "Hydrating" },
  complete: { tone: "green", label: "Complete" },
  disabled: { tone: "neutral", label: "Disabled" },
  stopped: { tone: "red", label: "Stopped" },
  closed: { tone: "neutral", label: "Closed" },
};

const cellClass = "flex items-center bg-raise px-3 py-2";

/**
 * How long a fill may run before it looks stuck.
 */
const SLOW_HYDRATION_MS = 15 * 60_000;

/**
 * The loaded share under which a cell with hydration off warns.
 */
const LOW_LOADED_RATIO = 0.5;

/**
 * Why a cell needs a look, if it does: a fill running long, hydration off
 * with most of the cell still in the bucket, or a fill celld gave up on.
 * celld logs no fill start and fills one cell at a time per Node, so a
 * fill's time runs from its restore and counts the wait behind the others.
 */
const warning = (cell: CellHydration, sinceRestore: number): string | null => {
  if (cell.status === "stopped") return "Hydration stopped";
  if (cell.status === "hydrating" && sinceRestore > SLOW_HYDRATION_MS)
    return `Hydrating longer than ${SLOW_HYDRATION_MS / 60_000} minutes since its restore, including any wait behind other fills on the Node`;
  if (cell.status === "disabled" && cell.loadedRatio != null && cell.loadedRatio < LOW_LOADED_RATIO)
    return `Hydration off with under ${percent(LOW_LOADED_RATIO)} loaded`;
  return null;
};

/**
 * The Node's paged cells as a table, or nothing when it restored none paged.
 */
export const HydrationPanel = ({
  cells,
  now = Date.now(),
}: {
  cells: readonly CellHydration[];
  now?: number;
}) => {
  if (cells.length === 0) return null;
  return (
    <div className="flex flex-col gap-1.5 text-[12px]">
      <span className="text-white/40">Cell hydration</span>
      <div
        role="table"
        aria-label="Cell hydration"
        className="grid grid-cols-[minmax(0,1.6fr)_repeat(6,minmax(0,1fr))] gap-px overflow-hidden rounded-[8px] bg-black/40"
      >
        <div role="row" className="contents">
          {["Cell", "Size", "Objects", "Status", "Loaded", "Elapsed", "Rate"].map((column) => (
            <span key={column} role="columnheader" className={cn(cellClass, "text-white/40")}>
              {column}
            </span>
          ))}
        </div>
        {cells.map((cell) => {
          const status = STATUS[cell.status];
          const sinceRestore = now - cell.startedAt;
          const notice = warning(cell, sinceRestore);
          return (
            <Fragment key={cell.cell}>
              <div role="row" className="contents font-mono text-white/90">
                <span role="cell" className={cn(cellClass, "min-w-0")} title={cell.cell}>
                  <span className="truncate">{cell.cell}</span>
                </span>
                <span role="cell" className={cellClass}>
                  {bytes(cell.restoreBytes)}
                </span>
                <span role="cell" className={cellClass}>
                  {cell.restoreObjects}
                </span>
                <span role="cell" className={cellClass}>
                  <Tag tone={status.tone}>{status.label}</Tag>
                </span>
                <span role="cell" className={cellClass}>
                  {percent(cell.loadedRatio)}
                </span>
                <span role="cell" className={cellClass}>
                  {duration(sinceRestore / 1000)}
                </span>
                <span role="cell" className={cellClass}>
                  {cell.rateMbps === 0 ? "off" : `${cell.rateMbps} MiB/s`}
                </span>
              </div>
              {cell.completed && (
                <div role="row" className="contents">
                  <span role="cell" className={cn(cellClass, "col-span-7 text-white/40")}>
                    Filled in {duration(cell.completed.elapsedMs / 1000)} · {cell.completed.pages}{" "}
                    pages · {cell.completed.faults} faults · {cell.completed.steps} steps
                  </span>
                </div>
              )}
              {notice && (
                <div role="row" className="contents">
                  <span role="cell" className={cn(cellClass, "col-span-7 text-warn")}>
                    {notice}
                  </span>
                </div>
              )}
            </Fragment>
          );
        })}
      </div>
    </div>
  );
};
