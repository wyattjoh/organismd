// A Node's D1 hydration: each cell it restored paged, how big the restore
// was, and where celld's background fill of it stands.
import { Fragment } from "react";
import { bytes, duration } from "./format.ts";
import type { CellHydration, HydrationStatus } from "./status.ts";
import { cn, Tag, type Tone } from "./ui/ui.tsx";

const STATUS: Record<HydrationStatus, { tone: Tone; label: string }> = {
  hydrating: { tone: "cyan", label: "Hydrating" },
  complete: { tone: "green", label: "Complete" },
  disabled: { tone: "neutral", label: "Disabled" },
  stopped: { tone: "red", label: "Stopped" },
};

const cellClass = "flex items-center bg-raise px-3 py-2";

/**
 * Time since the restore started, or celld's own fill time once complete.
 */
const elapsedSeconds = (cell: CellHydration, now: number) =>
  (cell.completed ? cell.completed.elapsedMs : now - cell.startedAt) / 1000;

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
      <span className="text-white/40">D1 hydration</span>
      <div
        role="table"
        aria-label="D1 hydration"
        className="grid grid-cols-[minmax(0,1.6fr)_repeat(5,minmax(0,1fr))] gap-px overflow-hidden rounded-[8px] bg-black/40"
      >
        <div role="row" className="contents">
          {["Cell", "Size", "Objects", "Status", "Elapsed", "Rate"].map((column) => (
            <span key={column} role="columnheader" className={cn(cellClass, "text-white/40")}>
              {column}
            </span>
          ))}
        </div>
        {cells.map((cell) => {
          const status = STATUS[cell.status];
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
                  {duration(elapsedSeconds(cell, now))}
                </span>
                <span role="cell" className={cellClass}>
                  {cell.rateMbps === 0 ? "off" : `${cell.rateMbps} MiB/s`}
                </span>
              </div>
              {cell.completed && (
                <div role="row" className="contents">
                  <span role="cell" className={cn(cellClass, "col-span-6 text-white/40")}>
                    {cell.completed.pages} pages · {cell.completed.faults} faults ·{" "}
                    {cell.completed.steps} steps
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
