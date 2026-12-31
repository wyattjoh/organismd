// Which of an App's Workers its Overview and Logs show, and the header that
// picks one.
import type { Html } from "effect/ui/html";
import type { WorkerConfig } from "./config.ts";
import type { WorkerRole } from "./status.ts";
import { Glyph } from "./ui/glyph.ts";
import { Icon } from "./ui/icon.ts";

/**
 * The Worker `worker` names among `workers`, else the primary Worker, else the
 * first: the one the App's Overview and Logs focus.
 */
export const focusedWorker = <W extends { script: string; role: string }>(
  workers: readonly W[],
  worker: string | undefined,
): W | undefined =>
  workers.find((w) => w.script === worker) ??
  workers.find((w) => w.role === "primary") ??
  workers[0];

/**
 * A Worker's name within its App: `mailer` from
 * `organismsample-mailer-dev-p3rr66xq2k`, as Alchemy generates
 * `<stack>-<name>-<stage>-<hash>` names, else the script itself.
 */
export const shortName = (app: string, worker: Pick<WorkerConfig, "role" | "script">): string => {
  if (worker.role === "router") return "router";
  const parts = worker.script.split("-");
  const generated = parts.length > 3 && /^(?=.*\d)[a-z\d]{10,}$/.test(parts.at(-1) ?? "");
  if (worker.script === app || !generated) return worker.script;
  return parts.slice(1, -2).join("-");
};

const ROLE = {
  router: "Router",
  primary: "Primary",
  member: undefined,
} satisfies Record<WorkerRole, string | undefined>;

// The App's own Workers, the primary Worker first, then the generated router.
const ORDER = { primary: 0, member: 1, router: 2 } satisfies Record<WorkerRole, number>;

/**
 * An App's Workers in the order the console lists them: the primary Worker, the
 * members, then the router.
 */
export const inOrder = <W extends { role: WorkerRole }>(workers: readonly W[]): W[] =>
  workers.toSorted((a, b) => ORDER[a.role] - ORDER[b.role]);

/**
 * A panel header choosing which of a multi-Worker App's Workers the panel
 * shows; nothing for an App with one Worker or none.
 *
 * @param h - The view's builders.
 * @param options - The App's Workers, the focused one and what a pick
 * sends: the script, or `undefined` for every Worker at once, the default.
 * @returns The header, if the App has a choice to make.
 */
export const WorkerPicker = <M>(
  h: Html.H<M>,
  options: {
    app: string;
    workers: readonly WorkerConfig[];
    worker: string | undefined;
    onSelect: (script: string | undefined) => M;
  },
) => {
  const { app, workers, onSelect } = options;
  if (workers.length < 2) return undefined;
  const focused = workers.find((worker) => worker.script === options.worker);
  return h.header
    .class("flex h-12 shrink-0 items-center gap-3 border-b border-hair bg-panel px-5 text-[13px]")
    .children(
      Glyph(h, "worker", "size-4"),
      h.div.class("relative flex min-w-0 items-center").children(
        h.select
          .attr("aria-label", "Worker")
          .value(focused?.script ?? "")
          .on("change", ({ value }) => onSelect(value === "" ? undefined : value))
          .class(
            "h-8 min-w-0 cursor-pointer appearance-none truncate rounded-[6px] border border-edge bg-canvas pr-8 pl-3 text-ink transition-colors hover:border-muted",
          )
          .children(
            h.option.key("").attr("value", "").children("All Workers"),
            inOrder(workers).map((worker) => {
              const role = ROLE[worker.role];
              const name = shortName(app, worker);
              return h.option
                .key(worker.script)
                .attr("value", worker.script)
                .children(
                  role === undefined || worker.role === "router" ? name : `${name} (${role})`,
                );
            }),
          ),
        Icon(h, "chevron").class("pointer-events-none absolute right-2.5 size-3.5 text-muted"),
      ),
      focused !== undefined &&
        shortName(app, focused) !== focused.script &&
        h.span
          .attr("title", focused.script)
          .class("truncate text-muted max-sm:hidden")
          .children(focused.script),
    );
};
