// The console, in the website's visual language: a sidebar, a row of figures
// over an Apps table, and each App's pages, its Overview opening on the graph
// of one Worker's committed bindings.
import * as Effect from "effect/Effect";
import * as Schema from "effect/Schema";
import * as Stream from "effect/Stream";
import { Command, Head, Router, Subscription, UiSchema, type View } from "effect/ui";
import { Html } from "effect/ui/html";
import { VersionFact } from "./bindings-strip.ts";
import { ConfigState, configState, Feed, Live } from "./data.ts";
import {
  bytes,
  measured,
  ceilingBytes,
  cpu,
  duration,
  ofCeiling,
  percent,
  shareOfCeiling,
  version,
} from "./format.ts";
import { DeploysPanel } from "./deploys-panel.ts";
import { showsPage } from "./features.ts";
import { AppJson } from "./json-panel.ts";
import { LogsPanel } from "./logs-panel.ts";
import { MetricsCard, MetricsPage } from "./metrics-panel.ts";
import { MetricsRange, rangeOf } from "./metrics.ts";
import { AppRoute, type AppPage } from "./routes.ts";
import { APP_PAGES, NavigationMenu, Sidebar } from "./sidebar.ts";
import {
  appHealth,
  AppStatus,
  oomKilled,
  readyInstances,
  Status,
  type InstanceView,
} from "./status.ts";
import { CopyValue } from "./ui/copy.ts";
import { Icon, type IconId } from "./ui/icon.ts";
import { HEALTH, INSTANCE_HEALTH, StatCard, StatusDot, Tag } from "./ui/ui.ts";
import { WorkerOverview } from "./worker-overview.ts";

const AppSort = Schema.Literals(["ascending", "descending"]);

/**
 * The direction the Apps table sorts its memory use column in.
 */
export type AppSort = typeof AppSort.Type;

/**
 * The sort a click on the memory use header switches to: the heaviest App
 * first, then reversed on each further click.
 */
export const nextSort = (sort: AppSort | null): AppSort =>
  sort === "descending" ? "ascending" : "descending";

const SORT_ICON = {
  ascending: "arrow-up",
  descending: "arrow-down",
} satisfies Record<AppSort, IconId>;

const appColumns =
  "grid grid-cols-[minmax(180px,1.2fr)_minmax(120px,0.8fr)_minmax(120px,0.8fr)_minmax(140px,1fr)_minmax(200px,1fr)_minmax(100px,0.6fr)_minmax(100px,0.6fr)_minmax(100px,0.6fr)]";

/**
 * An App's memory use: its fullest Instance's cgroup memory as a fraction of
 * that Instance's Ceiling, or `null` when no Instance reports both.
 */
export const memoryUse = (app: AppStatus): number | null =>
  app.instances.reduce<number | null>((highest, instance) => {
    const share = shareOfCeiling(instance.cgroup?.memoryCurrentBytes, instance.memoryMb);
    if (share === null) return highest;
    return highest === null || share > highest ? share : highest;
  }, null);

/**
 * Adds up a figure over every Instance of these Apps, or `null` when none
 * reports it.
 */
const sumOf = (
  apps: readonly AppStatus[],
  figure: (cgroup: InstanceView["cgroup"]) => number | null | undefined,
): number | null =>
  apps
    .flatMap((app) => app.instances)
    .map((instance) => figure(instance.cgroup) ?? null)
    .reduce((sum, value) => (value === null ? sum : (sum ?? 0) + value), null);

/**
 * The CPU these Apps' Instances use together, in percent of one core.
 */
export const cpuUse = (apps: readonly AppStatus[]): number | null =>
  sumOf(apps, (cgroup) => cgroup?.cpuPercent);

/**
 * The memory these Apps' Instances use together, in bytes.
 */
export const memoryInUse = (apps: readonly AppStatus[]): number | null =>
  sumOf(apps, (cgroup) => cgroup?.memoryCurrentBytes);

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

const ProtectedTag = <M>(h: Html.H<M>, app: AppStatus) =>
  app.protect === true && Tag(h, "neutral").children("Protected");

const StorageTag = <M>(h: Html.H<M>, app: AppStatus) =>
  app.storageWarning === true && Tag(h, "amber").children(`Over ${app.storageWarnAtMb} MiB`);

/**
 * An `OOM` Tag for an Instance the kernel killed over its Ceiling.
 */
const OomTag = <M>(h: Html.H<M>, killed: boolean) => killed && Tag(h, "red").children("OOM");

/**
 * The Apps table: each App's health, Version, Instances and memory use against
 * the Ceiling, flagged when any of its Instances was OOM killed.
 */
export const AppsTable = <M>(
  h: Html.H<M>,
  options: {
    apps: readonly AppStatus[];
    sort: AppSort | null;
    onSort: M;
  },
) => {
  const { apps, sort, onSort } = options;
  const heading = () =>
    h.span.attr("role", "columnheader").class("flex items-center px-5 text-[14px] text-muted");
  const cell = () => h.span.attr("role", "cell").class("flex min-w-0 items-center px-5");
  return h.div.class("relative overflow-x-auto rounded-[12px] border border-hair").children(
    h.div
      .attrs({ role: "table", "aria-label": "Apps" })
      .class("min-w-[960px] bg-panel")
      .children(
        h.div
          .attr("role", "row")
          .class(appColumns, "h-11")
          .children(
            ["App", "Status", "Version", "Instances"].map((label) => heading().children(label)),
            heading()
              .attr("aria-sort", sort ?? undefined)
              .children(
                h.button
                  .attr("type", "button")
                  .on("click", onSort)
                  .class(
                    "flex cursor-pointer items-center gap-1.5 transition-colors hover:text-ink",
                  )
                  .children(
                    "Memory use",
                    Icon(h, sort ? SORT_ICON[sort] : "sort").class("size-3.5"),
                  ),
              ),
            heading().children("Limit"),
            heading().children("CPU"),
            heading().children("Storage"),
          ),
        sortApps(apps, sort).map((app) => {
          const health = HEALTH[appHealth(app)];
          return h.a
            .key(app.name)
            .attrs({ role: "row", href: AppRoute.AppOverview.href({ params: { app: app.name } }) })
            .class(
              appColumns,
              "h-14 w-full -outline-offset-2 border-t border-hair text-left text-[14px] transition-colors hover:bg-raised",
            )
            .children(
              cell().class("gap-2 font-medium").children(app.name, ProtectedTag(h, app)),
              cell().children(Tag(h, health.tone).children(health.label)),
              cell()
                .attr("title", app.version ?? undefined)
                .class("font-mono text-[12px] text-ink")
                .children(h.span.class("truncate").children(version(app.version))),
              cell()
                .class("gap-1")
                .children(
                  h.span.class("font-medium tabular-nums").children(String(readyInstances(app))),
                  h.span.class("text-muted").children(`/ ${app.instances.length} ready`),
                ),
              cell()
                .class("gap-2 tabular-nums")
                .children(percent(memoryUse(app)), OomTag(h, app.instances.some(oomKilled))),
              cell()
                .class("text-muted tabular-nums")
                .children(app.memoryMb ? `${app.memoryMb} MiB` : "auto"),
              cell()
                .class("tabular-nums")
                .children(cpu(cpuUse([app]))),
              cell()
                .attr("title", measured(app.storageUse?.measuredAt))
                .class("gap-2 tabular-nums")
                .children(bytes(app.storageUse?.bytes), StorageTag(h, app)),
            );
        }),
      ),
  );
};

const OverviewMessage = UiSchema.TaggedEnum({ ClickedMemorySort: {} });

const Overview = Html.component({
  name: "Overview",
  props: Schema.Struct({ status: Status }),
  model: Schema.Struct({ sort: Schema.NullOr(AppSort) }),
  message: OverviewMessage,
}).make({
  init: () => ({ sort: null }),
  update: {
    ClickedMemorySort: ($) => ({ sort: nextSort($.model.sort) }),
  },
  view: (h, { sort }) => {
    const { apps } = h.props.status;
    const instances = apps.reduce((n, app) => n + app.instances.length, 0);
    const ready = apps.reduce((n, app) => n + readyInstances(app), 0);
    const converged = apps.filter((app) => app.converged).length;
    return h.div.class("flex flex-col gap-7").children(
      h.div
        .class("flex flex-wrap gap-px overflow-hidden rounded-[12px] border border-hair bg-hair")
        .children(
          StatCard(h, { label: "Apps", value: apps.length }),
          StatCard(h, { label: "Ready Instances", value: ready, unit: `/${instances}` }),
          StatCard(h, { label: "Converged", value: converged, unit: `/${apps.length}` }),
          StatCard(h, { label: "Memory in use", value: bytes(memoryInUse(apps)) }),
          StatCard(h, { label: "CPU, of one core", value: cpu(cpuUse(apps)) }),
        ),
      AppsTable(h, {
        apps,
        sort,
        onSort: OverviewMessage.ClickedMemorySort(),
      }),
    );
  },
});

// Why a deleting App is still here.
const CleanupError = <M>(h: Html.H<M>, app: AppStatus) =>
  app.cleanupError !== null &&
  h.div
    .class("rounded-[12px] border border-err/40 bg-panel px-5 py-4")
    .children(
      h.div
        .class("flex items-center gap-2 text-[14px] text-err")
        .children(
          Icon(h, "warning").class("size-4"),
          `Cleanup failed, retrying in ${duration((app.cleanupRetryRemainingMs ?? 0) / 1000)}`,
        ),
      h.pre
        .class("mt-2 font-mono text-[12px] whitespace-pre-wrap text-muted")
        .children(app.cleanupError),
    );

/**
 * A memory bar's fill: red once the Instance was OOM killed.
 */
const memoryFill = (instance: InstanceView): string =>
  oomKilled(instance) ? "bg-err" : "bg-purple";

/**
 * An Instance's cgroup memory drawn over its peak, each a meter against the
 * Ceiling, or nothing without a Ceiling or either figure. A meter stops at
 * the Ceiling; its text still says how far past it the Instance is.
 */
const MemoryBar = <M>(h: Html.H<M>, instance: InstanceView) => {
  const ceilingMb = instance.memoryMb;
  const ceiling = ceilingBytes(ceilingMb);
  const figures = [
    { label: "In use", value: instance.cgroup?.memoryCurrentBytes, layer: "z-10" },
    { label: "Peak", value: instance.cgroup?.memoryPeakBytes, layer: "opacity-30" },
  ].flatMap(({ value, ...figure }) =>
    value === null || value === undefined ? [] : [{ ...figure, value }],
  );
  if (ceilingMb === null || ceiling === null || figures.length === 0) return undefined;
  return h.div.class("relative h-1.5 overflow-hidden rounded-full bg-hair").children(
    figures.map(({ label, value, layer }) =>
      h.div
        .attrs({
          role: "meter",
          "aria-label": label,
          "aria-valuemin": "0",
          "aria-valuemax": String(ceilingMb),
          "aria-valuenow": String(Math.min(Math.round(value / (1024 * 1024)), ceilingMb)),
          "aria-valuetext": ofCeiling(value, ceilingMb),
        })
        .class("absolute inset-y-0 left-0 rounded-full", layer, memoryFill(instance))
        .style({ width: `${Math.min(value / ceiling, 1) * 100}%` }),
    ),
  );
};

/**
 * One Instance: its health, memory against its Ceiling as a bar and figures,
 * CPU and OOM kills, all measured by organismd.
 */
export const InstanceCard = <M>(h: Html.H<M>, instance: InstanceView) => {
  const health = INSTANCE_HEALTH[instance.health];
  const { cgroup } = instance;
  const figure = (label: string, value: View.Input<M>) =>
    h.div
      .class("flex min-w-0 flex-col items-start gap-0.5 bg-canvas px-3 py-2")
      .children(h.span.class("text-muted").children(label), value);
  const text = (value: string) =>
    h.span.class("max-w-full truncate font-mono text-ink").children(value);
  return h.div
    .class("flex flex-col gap-4 rounded-[12px] border border-hair bg-panel p-5")
    .children(
      h.div
        .class("flex items-center gap-2.5")
        .children(
          StatusDot(h, health.tone),
          h.span.class("font-medium").children(instance.name),
          h.span
            .class("ml-auto flex items-center gap-2")
            .children(OomTag(h, oomKilled(instance)), Tag(h, health.tone).children(health.label)),
        ),
      MemoryBar(h, instance),
      h.div
        .class(
          "grid grid-cols-3 gap-px overflow-hidden rounded-[8px] border border-hair bg-hair text-[12px]",
        )
        .children(
          figure("Uptime", text(duration(instance.uptimeSeconds))),
          figure("Ceiling", text(bytes(ceilingBytes(instance.memoryMb)))),
          figure("CPU", text(cpu(cgroup?.cpuPercent))),
          figure("In use", text(ofCeiling(cgroup?.memoryCurrentBytes, instance.memoryMb))),
          figure("Peak", text(ofCeiling(cgroup?.memoryPeakBytes, instance.memoryMb))),
          figure("OOM kills", text(String(cgroup?.oomKills ?? "—"))),
          figure("Restarts", text(String(instance.restarts))),
          figure("PID", text(String(instance.pid))),
          figure(
            "Serves",
            CopyValue(h, { key: instance.id, props: { text: instance.version, label: "Version" } }),
          ),
        ),
      instance.error !== null &&
        h.p.class("font-mono text-[12px] text-err").children(instance.error),
      instance.backoff !== null &&
        h.p
          .class("text-[12px] text-warn")
          .children(
            `Restarting in ${duration(instance.backoff.remainingMs / 1000)} of a ${duration(instance.backoff.delayMs / 1000)} backoff`,
          ),
    );
};

const AppInstances = <M>(h: Html.H<M>, app: AppStatus) =>
  h.div.class("grid grid-cols-1 gap-3 lg:grid-cols-2").children(
    app.instances.length === 0 && h.p.class("text-[14px] text-muted").children("No Instances."),
    app.instances.map((instance) => InstanceCard(h, instance).key(instance.id)),
  );

/**
 * Where the Overview's card leads: the Metrics page of `worker`, if one is to
 * be named. The card shows 24 hours, so what it opens does, whatever range was
 * last.
 */
export const cardHref = (
  page: Extract<AppPage, { _tag: "AppOverview" }>,
  worker: string | undefined,
) => {
  const { range: _, ...search } = page.search;
  return AppRoute.print({
    ...page,
    _tag: "AppMetrics",
    search: worker === undefined ? search : { ...search, worker },
  });
};

/**
 * One of an App's pages.
 */
const AppDetail = <M>(
  h: Html.H<M>,
  options: {
    app: AppStatus;
    config: ConfigState;
    page: AppPage;
    onSelectWorker: (script: string | undefined) => M;
    onSelectRange: (range: MetricsRange) => M;
  },
) => {
  const { app, config, page, onSelectWorker, onSelectRange } = options;
  const { worker } = page.search;
  if (page._tag === "AppLogs") {
    return LogsPanel(h, { app: app.name, config, worker, onSelectWorker });
  }
  if (page._tag === "AppMetrics") {
    const range = rangeOf(page.search.range);
    return MetricsPage(h, { app, config, worker, range, onSelectWorker, onSelectRange });
  }
  if (page._tag === "AppDeploys") return DeploysPanel(h, app.name);
  if (page._tag === "AppInstances") return AppInstances(h, app);
  if (page._tag === "AppStatusJson") return AppJson(h, { view: "status", app, config });
  if (page._tag === "AppConfigJson") return AppJson(h, { view: "config", app, config });
  // The Worker the card shows: the one selected, else the primary.
  const shown =
    app.workers.find((candidate) => candidate.script === worker) ??
    app.workers.find((candidate) => candidate.role === "primary");
  return h.div.class("flex min-h-0 flex-1 flex-col gap-5").children(
    CleanupError(h, app),
    WorkerOverview(h, { app, config, worker, onSelectWorker }),
    shown !== undefined &&
      MetricsCard(h, {
        app,
        worker: shown.script,
        // The page opens on the figures the card shows.
        href: cardHref(page, app.workers.length > 1 ? shown.script : undefined),
      }),
  );
};

const ConsoleMessage = UiSchema.TaggedEnum({
  ChangedRoute: { route: AppRoute },
  ReceivedFeed: { feed: Feed },
  SelectedWorker: { worker: Schema.NullOr(Schema.String) },
  SelectedRange: { range: MetricsRange },
});

/**
 * Whether a navigation only selects another Worker in the same App's Overview.
 */
const selectsWorker = (from: AppRoute, to: AppRoute): boolean =>
  from._tag === "AppOverview" &&
  to._tag === "AppOverview" &&
  from.params.app === to.params.app &&
  from.search.worker !== to.search.worker;

/**
 * One step of the breadcrumb: a link, or without one the page being shown.
 */
const Crumb = <M>(h: Html.H<M>, label: string, href: string | undefined) =>
  h.li
    .key(label)
    .class(
      "flex min-w-0 items-center not-first:before:mx-3 not-first:before:text-edge not-first:before:content-['/'/'']",
    )
    .children(
      href === undefined
        ? h.span.attr("aria-current", "page").class("truncate").children(label)
        : h.a
            .attr("href", href)
            .class("truncate text-muted transition-colors duration-150 hover:text-soft")
            .children(label),
    );

const TITLE = "text-[28px] leading-tight font-semibold tracking-[-0.035em]";

const Notice = <M>(h: Html.H<M>, text: string, tone: "text-muted" | "text-err") =>
  h.div.class("grid h-dvh place-items-center", tone).children(text);

const NotFound = <M>(h: Html.H<M>, text: string) =>
  h.div
    .class("grid h-dvh place-content-center justify-items-center gap-3")
    .children(
      h.h1.class(TITLE).children(text),
      h.a
        .attr("href", AppRoute.Apps.href())
        .class("text-soft underline decoration-edge underline-offset-4")
        .children("See all Apps"),
    );

// An App's Overview goes by the App's name alone, and a JSON page, which the
// sidebar lists under that heading, says so.
const sectionOf = (page: AppPage): string | undefined => {
  if (page._tag === "AppOverview") return undefined;
  const { label } = APP_PAGES[page._tag];
  return page._tag === "AppStatusJson" || page._tag === "AppConfigJson" ? `JSON ${label}` : label;
};

/**
 * A page's heading: its App and section, or the list of Apps.
 */
const headingOf = (page: AppPage | undefined): string =>
  page ? [page.params.app, sectionOf(page)].filter(Boolean).join(" ") : "Apps";

/**
 * The document's title for a page, which the browser's history also lists.
 */
const titleOf = (route: AppRoute): string => {
  if (route._tag === "Apps") return "Organism";
  if (route._tag === "NotFound") return "Page not found · Organism";
  return [route.params.app, sectionOf(route), "Organism"].filter(Boolean).join(" · ");
};

export const TopBar = <M>(
  h: Html.H<M>,
  options: {
    status: Status;
    app: AppStatus | undefined;
    page: AppPage | undefined;
    feed: Feed;
  },
) => {
  const { status, app, page, feed } = options;
  const section = page && sectionOf(page);
  const health = app && HEALTH[appHealth(app)];
  return h.header
    .class(
      "sticky top-0 z-20 flex h-14 shrink-0 items-center gap-3 border-b border-hair bg-canvas px-4 sm:px-5",
    )
    .children(
      NavigationMenu(h, { apps: status.apps, page }),
      h.nav
        .attr("aria-label", "Breadcrumb")
        .class("min-w-0")
        .children(
          h.ol
            .class("flex items-center text-[14px] whitespace-nowrap")
            .children(
              Crumb(h, "Apps", page && AppRoute.Apps.href()),
              page &&
                Crumb(
                  h,
                  page.params.app,
                  section && AppRoute.print({ ...page, _tag: "AppOverview" }),
                ),
              section && Crumb(h, section, undefined),
            ),
        ),
      h.div.class("ml-auto flex shrink-0 items-center gap-3").children(
        // Wide screens say so in the sidebar.
        !feed.connected &&
          h.span.class("flex lg:hidden").children(Tag(h, "amber").children("Reconnecting")),
        h.div
          .class("hidden md:block")
          .children(
            app
              ? h.div.class("w-[240px]").children(VersionFact(h, app))
              : h.span
                  .class("text-[13px] text-muted")
                  .children("Organism ID ", h.span.class("text-ink").children(status.id)),
          ),
        app && h.span.class("hidden sm:flex").children(ProtectedTag(h, app)),
        app && h.span.class("hidden sm:flex").children(StorageTag(h, app)),
        // Narrow screens keep the room for the breadcrumb.
        health &&
          h.span.class("hidden sm:flex").children(Tag(h, health.tone).children(health.label)),
      ),
    );
};

/**
 * Which way the sidebar slides between two routes: `sidebar-in` from the Apps
 * into an App's pages, `sidebar-out` back to them, or not at all.
 */
export const sidebarSlide = (
  from: AppRoute,
  to: AppRoute,
): "sidebar-in" | "sidebar-out" | undefined => {
  if (from._tag === "NotFound" || to._tag === "NotFound") return undefined;
  if (from._tag === "Apps" && to._tag !== "Apps") return "sidebar-in";
  if (from._tag !== "Apps" && to._tag === "Apps") return "sidebar-out";
  return undefined;
};

/**
 * The console: the live feed, and the App and Worker the URL selects.
 */
export const Console = Html.component({
  name: "Console",
  props: Schema.Struct({ route: AppRoute }),
  model: Schema.Struct({ route: AppRoute, feed: Feed }),
  message: ConsoleMessage,
}).make({
  init: ($) => ({
    route: $.props.route,
    feed: { snapshot: null, error: null, connected: false, updatedAt: 0 },
  }),
  update: {
    ChangedRoute: ($, { route }) => {
      const next = $.evolve({ route: () => route });
      // The Worker's bindings unfold from it.
      if (selectsWorker($.model.route, route)) return next.viewTransition(["worker"]);
      // The sidebar slides on into an App's pages, and back to the Apps.
      const slide = sidebarSlide($.model.route, route);
      return slide === undefined ? next : next.viewTransition([slide]);
    },
    ReceivedFeed: ($, { feed }) => ({ ...$.model, feed }),
    SelectedRange: ($, { range }) => {
      const { route } = $.model;
      if (route._tag === "Apps" || route._tag === "NotFound") return $.model;
      return $.run(
        Router.patchSearch(
          AppRoute,
          route,
          // 24 hours is what an address without a range shows.
          { range: range === "24h" ? undefined : range },
          { history: "push" },
        ).pipe(Command.asNoop),
      );
    },
    SelectedWorker: ($, { worker }) => {
      const { route } = $.model;
      if (route._tag === "Apps" || route._tag === "NotFound") return $.model;
      // Unlike a push, a search patch keeps the page's scroll and focus.
      return $.run(
        Router.patchSearch(
          AppRoute,
          route,
          { worker: worker ?? undefined },
          { history: "push" },
        ).pipe(Command.asNoop),
      );
    },
  },
  subscriptions: ({ model }) => [
    Router.subscription(AppRoute, model.route, (route) => ConsoleMessage.ChangedRoute({ route })),
    Subscription.make(
      "feed",
      Stream.unwrap(Effect.map(Live, (live) => live.feed)).pipe(
        Stream.map((feed) => ConsoleMessage.ReceivedFeed({ feed })),
      ),
    ),
  ],
  head: ({ model }) => [Head.title(titleOf(model.route))],
  view: (h, { route, feed }) => {
    if (route._tag === "NotFound" || (route._tag !== "Apps" && !showsPage(route._tag))) {
      return NotFound(h, "Page not found");
    }
    if (feed.snapshot === null) {
      return feed.error === null
        ? Notice(h, "Loading Organism…", "text-muted")
        : Notice(h, `Couldn't read status: ${feed.error}`, "text-err");
    }
    const { status } = feed.snapshot;
    const page = route._tag === "Apps" ? undefined : route;
    const app = page && status.apps.find((candidate) => candidate.name === page.params.app);
    if (page && app === undefined) return NotFound(h, `No App named ${page.params.app}`);
    // A view marked `data-fill-viewport` takes the height left on the page and
    // scrolls inside itself.
    const column = h.div.class(
      "flex min-h-dvh min-w-0 flex-1 flex-col has-data-fill-viewport:h-[max(100dvh,36rem)]",
    );
    return h.div.class("flex").children(
      Sidebar(h, { apps: status.apps, page, feed }),
      column.children(
        TopBar(h, { status, app, page, feed }),
        h.main.class("flex min-h-0 flex-1 flex-col gap-5 p-4 sm:p-5").children(
          // The breadcrumb shows the page's name; the heading names it to
          // assistive technology.
          h.h1.class("sr-only").children(headingOf(page)),
          page && app
            ? AppDetail(h, {
                app,
                config: configState(feed, app),
                page,
                onSelectWorker: (script) =>
                  ConsoleMessage.SelectedWorker({ worker: script ?? null }),
                onSelectRange: (range) => ConsoleMessage.SelectedRange({ range }),
              })
            : Overview(h, { props: { status } }),
        ),
      ),
    );
  },
});
