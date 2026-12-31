// An App's live Node output, its Logs page: every Worker's lines, each
// naming its Worker, or one Worker's, with the Node's, which no Worker
// printed and are labelled so, in monospace toned by level, following the newest line until the
// viewer scrolls up.
import * as Effect from "effect/Effect";
import * as Queue from "effect/Queue";
import * as Schema from "effect/Schema";
import * as Stream from "effect/Stream";
import { Mount, Subscription, UiSchema } from "effect/ui";
import { Html } from "effect/ui/html";
import { Live, LogWindow, workersIn, type ConfigState } from "./data.ts";
import type { LogTarget } from "./feed.ts";
import type { LogLine } from "./messages.ts";
import { TextButton } from "./ui/ui.ts";
import { shortName, WorkerPicker } from "./worker-picker.ts";

// Each level's label and colour, and the colour its message takes.
const LEVEL: Record<LogLine["level"], { label: string; tone: string; text: string }> = {
  error: { label: "Error", tone: "text-err", text: "text-err" },
  warn: { label: "Warn", tone: "text-warn", text: "text-ink" },
  info: { label: "Info", tone: "text-info", text: "text-ink" },
  log: { label: "Log", tone: "text-muted", text: "text-ink" },
  debug: { label: "Debug", tone: "text-muted", text: "text-muted" },
};

// How close to the bottom, in pixels, still counts as following.
const FOLLOW_SLACK = 24;

const time = (ts: number) => new Date(ts).toISOString().slice(11, 23);

// The oldest line's date and time, in UTC as each line's time is.
const since = (ts: number) => {
  const date = new Date(ts);
  const day = date.toLocaleDateString("en-US", { timeZone: "UTC", month: "short", day: "numeric" });
  return `${day}, ${time(ts).slice(0, 8)} UTC`;
};

/**
 * Keeps a scroller at its end while `following`, as lines up to `end`
 * arrive, and reports whether the viewer has left the end or come back.
 */
export const TailLogs = Mount.makeStream(
  "TailLogs",
  { args: { following: Schema.Boolean, end: Schema.Number } },
  (scroller: HTMLElement, _args, changes) =>
    Stream.callback<boolean>(
      Effect.fnUntraced(function* (queue) {
        let top = scroller.scrollTop;
        yield* Effect.acquireRelease(
          Effect.sync(() => {
            const onScroll = () => {
              const { scrollHeight, scrollTop, clientHeight } = scroller;
              const up = scrollTop < top;
              top = scrollTop;
              // New lines also leave the end behind, before they are followed.
              if (scrollHeight - scrollTop - clientHeight <= FOLLOW_SLACK) {
                Queue.offerUnsafe(queue, true);
              } else if (up) {
                Queue.offerUnsafe(queue, false);
              }
            };
            scroller.addEventListener("scroll", onScroll, { passive: true });
            return onScroll;
          }),
          (onScroll) => Effect.sync(() => scroller.removeEventListener("scroll", onScroll)),
        );
        yield* changes.pipe(
          Stream.runForEach(({ following }) =>
            Effect.sync(() => {
              if (!following) return;
              scroller.scrollTop = scroller.scrollHeight;
              top = scroller.scrollTop;
            }),
          ),
          Effect.forkScoped,
        );
      }),
    ),
);

const LogRow = <M>(
  h: Html.H<M>,
  line: LogLine,
  source: ((script: string) => string) | undefined,
) => {
  const level = LEVEL[line.level];
  const from = line.worker === null ? "Node" : source?.(line.worker);
  return h.div
    .class("flex items-center gap-3 whitespace-pre")
    .children(
      h.span.class("shrink-0 text-muted").children(time(line.ts)),
      h.span.class("shrink-0 text-muted").children(line.node),
      h.span.class("w-[5ch] shrink-0", level.tone).children(level.label),
      from !== undefined &&
        h.span
          .class(
            "shrink-0",
            source !== undefined && "w-[16ch] truncate",
            line.worker === null ? "text-soft" : "text-violet",
          )
          .children(from),
      h.span.class(level.text).children(line.message),
    );
};

/**
 * The lines of an App's logs, or a notice while there are none to show, over
 * how far back they reach. The window's `offset` keeps each row's key as
 * older lines go. With `source`, each line names the Worker that printed it.
 */
export const LogsView = <M>(
  h: Html.H<M>,
  options: {
    logs: LogWindow | null;
    following: boolean;
    source?: ((script: string) => string) | undefined;
    onScroll: (following: boolean) => M;
  },
) => {
  const { logs, following, source, onScroll } = options;
  const oldest = logs?.lines[0];
  if (logs === null || oldest === undefined) {
    return h.p
      .class("p-5 text-[14px] text-muted")
      .children(logs === null ? "Connecting to logs…" : "No log lines yet.");
  }
  return h.div.class("flex min-h-0 flex-1 flex-col").children(
    h.div
      .attrs({ tabindex: "0", role: "log", "aria-label": "Log lines", "aria-live": "off" })
      .class(
        "flex min-h-0 flex-1 flex-col gap-1 overflow-auto p-5 -outline-offset-2 font-mono text-[12px] leading-5",
      )
      .onMount(
        TailLogs({ following, end: logs.offset + logs.lines.length }).pipe(Mount.map(onScroll)),
      )
      .children(
        logs.lines.map((line, index) => LogRow(h, line, source).key(String(logs.offset + index))),
      ),
    h.footer
      .class(
        "flex h-10 shrink-0 items-center justify-between gap-4 border-t border-hair px-5 text-[12px] text-muted",
      )
      .children(
        h.span(`Logs since ${since(oldest.ts)}`),
        !following && TextButton(h).on("click", onScroll(true)).children("Jump to latest"),
      ),
  );
};

/**
 * What an App's Logs panel follows: nothing yet while its Workers load,
 * then the picked `worker`, or every line without one, or when the App has
 * no such Worker.
 */
export const logTarget = (
  app: string,
  config: ConfigState,
  worker: string | undefined,
): LogTarget | undefined => {
  if (config._tag === "Pending") return undefined;
  return { app, worker: workersIn(config).find(({ script }) => script === worker)?.script ?? null };
};

const AppLogsMessage = UiSchema.TaggedEnum({
  ReceivedLogs: { logs: LogWindow },
  ScrolledLogs: { following: Schema.Boolean },
});

/**
 * Follows one target's logs live for as long as it is shown. Key it by the
 * target, so a new one starts a fresh view at its newest line.
 */
export const AppLogs = Html.component({
  name: "AppLogs",
  props: Schema.Struct({
    app: Schema.String,
    worker: Schema.NullOr(Schema.String),
    /** Whether each line names its Worker. */
    named: Schema.Boolean,
  }),
  model: Schema.Struct({ logs: Schema.NullOr(LogWindow), following: Schema.Boolean }),
  message: AppLogsMessage,
}).make({
  init: () => ({ logs: null, following: true }),
  update: {
    ReceivedLogs: ($, { logs }) => ({ ...$.model, logs }),
    ScrolledLogs: ($, { following }) => $.evolve({ following }),
  },
  subscriptions: ({ props }) => [
    Subscription.make("logs", [props.app, props.worker], ([app, worker]) =>
      Stream.unwrap(Effect.map(Live, (live) => live.logs({ app, worker }))).pipe(
        Stream.map((logs) => AppLogsMessage.ReceivedLogs({ logs })),
      ),
    ),
  ],
  view: (h, { logs, following }) =>
    LogsView(h, {
      logs,
      following,
      source: h.props.named
        ? (script) => shortName(h.props.app, { role: "member", script })
        : undefined,
      onScroll: (following) => AppLogsMessage.ScrolledLogs({ following }),
    }),
});

/**
 * The Logs page: every Worker's lines under a header that narrows them to one.
 * It fills the height its page has left (`data-fill-viewport`).
 */
export const LogsPanel = <M>(
  h: Html.H<M>,
  options: {
    app: string;
    config: ConfigState;
    worker: string | undefined;
    onSelectWorker: (script: string | undefined) => M;
  },
) => {
  const { app, config, worker } = options;
  const target = logTarget(app, config, worker);
  const workers = workersIn(config);
  return h.section
    .attrs({ "aria-label": "Logs", "data-fill-viewport": "" })
    .class(
      "flex min-h-0 min-w-0 flex-1 flex-col overflow-hidden rounded-[12px] border border-hair bg-panel",
    )
    .children(
      h.h2.class("sr-only").children("Logs"),
      WorkerPicker(h, {
        app,
        workers,
        worker,
        onSelect: options.onSelectWorker,
      }),
      target
        ? AppLogs(h, {
            key: JSON.stringify([target.app, target.worker]),
            props: { ...target, named: target.worker === null && workers.length > 1 },
          })
        : LogsView(h, {
            logs: null,
            following: true,
            onScroll: () => options.onSelectWorker(worker),
          }),
    );
};
