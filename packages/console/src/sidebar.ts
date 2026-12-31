// The console's navigation: a column on the left of every page, listing the
// Apps or, inside one, that App's pages. Narrow screens open the same
// navigation from a menu button.
import * as Effect from "effect/Effect";
import * as Schema from "effect/Schema";
import type * as Scope from "effect/Scope";
import * as Stream from "effect/Stream";
import { Component, Mount } from "effect/ui";
import type { Html } from "effect/ui/html";
import type { Feed } from "./data.ts";
import { SHOWS_LOGS, SHOWS_METRICS } from "./features.ts";
import { AppRoute, type AppPage } from "./routes.ts";
import { appHealth, type AppStatus } from "./status.ts";
import { Icon, type IconId } from "./ui/icon.ts";
import { HEALTH, StatusDot, Tag } from "./ui/ui.ts";

/**
 * What the navigation calls each page of an App, and its icon.
 */
export const APP_PAGES = {
  AppOverview: { label: "Overview", icon: "overview" },
  AppDeploys: { label: "Deploys", icon: "deploys" },
  AppMetrics: { label: "Metrics", icon: "metrics" },
  AppLogs: { label: "Logs", icon: "logs" },
  AppInstances: { label: "Instances", icon: "instances" },
  AppStatusJson: { label: "Status", icon: "json" },
  AppConfigJson: { label: "Config", icon: "config" },
} satisfies Record<AppPage["_tag"], { label: string; icon: IconId }>;

type NavigationOptions = {
  apps: readonly AppStatus[];
  /** The App's page being shown, or none on the list of Apps. */
  page: AppPage | undefined;
};

const NavLink = <M>(h: Html.H<M>, href: string, current: boolean) =>
  h.a
    .attrs({ href, "aria-current": current ? "page" : undefined })
    .class(
      "flex h-9 shrink-0 items-center gap-3 rounded-[6px] px-3 text-[14px] text-muted -outline-offset-2 transition-colors duration-150 hover:bg-panel hover:text-ink aria-[current=page]:bg-raised aria-[current=page]:text-ink",
    );

const NavIcon = <M>(h: Html.H<M>, id: IconId) => Icon(h, id).class("size-4 shrink-0");

const Group = <M>(h: Html.H<M>, label: string) =>
  h.h2.class("px-3 pt-5 pb-2 text-[12px] text-muted").children(label);

const Links = <M>(h: Html.H<M>, label: string) =>
  h.nav.attr("aria-label", label).class("flex min-h-0 flex-1 flex-col gap-px overflow-y-auto");

const AppLinks = <M>(h: Html.H<M>, apps: readonly AppStatus[]) =>
  Links(h, "Apps")
    .key("apps")
    .children(
      NavLink(h, AppRoute.Apps.href(), true).children(NavIcon(h, "apps"), "Apps"),
      apps.length > 0 && Group(h, "All Apps"),
      apps.map((app) => {
        const health = HEALTH[appHealth(app)];
        return NavLink(h, AppRoute.AppOverview.href({ params: { app: app.name } }), false)
          .key(app.name)
          .children(
            h.span
              .class("grid size-4 shrink-0 place-items-center")
              .children(StatusDot(h, health.tone)),
            h.span.class("truncate").children(app.name),
            h.span.class("sr-only").children(health.label),
          );
      }),
    );

const PageLinks = <M>(h: Html.H<M>, page: AppPage, app: AppStatus | undefined) => {
  // Every page keeps the search, and with it the focused Worker.
  const link = (tag: AppPage["_tag"], count?: number) =>
    NavLink(h, AppRoute.print({ ...page, _tag: tag }), page._tag === tag)
      .key(tag)
      .children(
        NavIcon(h, APP_PAGES[tag].icon),
        APP_PAGES[tag].label,
        count !== undefined &&
          h.span.class("ml-auto text-[12px] text-muted tabular-nums").children(String(count)),
      );
  return Links(h, page.params.app)
    .key("pages")
    .children(
      h.div
        .class("relative mb-1 flex h-9 shrink-0 items-center justify-center px-10")
        .children(
          h.a
            .attrs({ href: AppRoute.Apps.href(), "aria-label": "Back to Apps" })
            .class(
              "absolute inset-0 flex items-center rounded-[6px] px-3 text-muted -outline-offset-2 transition-colors duration-150 hover:bg-panel hover:text-ink",
            )
            .children(NavIcon(h, "back")),
          h.span
            .class("pointer-events-none relative truncate text-[14px] font-medium")
            .children(page.params.app),
        ),
      link("AppOverview"),
      link("AppDeploys"),
      SHOWS_METRICS && link("AppMetrics"),
      SHOWS_LOGS && link("AppLogs"),
      link("AppInstances", app?.instances.length ?? 0),
      Group(h, "JSON"),
      link("AppStatusJson"),
      link("AppConfigJson"),
    );
};

/**
 * The navigation's contents: the way home, then the Apps, or the pages of the
 * App being shown under a way back to them.
 */
export const Navigation = <M>(h: Html.H<M>, { apps, page }: NavigationOptions) => [
  h.a
    .key("home")
    .attr("href", AppRoute.Apps.href())
    .class(
      "flex h-14 shrink-0 items-center gap-2.5 px-2 text-[16px] font-semibold tracking-[-0.03em] -outline-offset-2",
    )
    .children(h.img.attrs({ src: "/favicon.svg", alt: "" }).class("size-8"), "Organism"),
  page === undefined
    ? AppLinks(h, apps)
    : PageLinks(
        h,
        page,
        apps.find((app) => app.name === page.params.app),
      ),
];

// That the feed is down and the figures stale, or nothing while it is live.
const Reconnecting = <M>(h: Html.H<M>, feed: Feed) =>
  !feed.connected &&
  h.div
    .key("reconnecting")
    .class("flex shrink-0 flex-col items-start gap-2 border-t border-hair px-3 py-4")
    .children(
      Tag(h, "amber").children("Reconnecting"),
      h.span
        .class("text-[12px] text-muted")
        .children(`Last updated ${new Date(feed.updatedAt).toLocaleTimeString()}`),
    );

/**
 * The column on wide screens, which stays put while the page scrolls.
 */
export const Sidebar = <M>(h: Html.H<M>, options: NavigationOptions & { feed: Feed }) =>
  h.aside
    .class("sticky top-0 flex h-dvh w-64 shrink-0 flex-col border-r border-hair px-2 max-lg:hidden")
    .children(Navigation(h, options), Reconnecting(h, options.feed));

/**
 * Closes a popover when one of its links is used or `path` changes.
 */
const CloseOnNavigation = Mount.make(
  "CloseOnNavigation",
  { args: { path: Schema.String } },
  Effect.fnUntraced(function* (
    popover: HTMLElement,
    _args: { readonly path: string },
    changes: Stream.Stream<{ readonly path: string }>,
  ): Effect.fn.Return<Component.Noop, never, Scope.Scope> {
    yield* Effect.acquireRelease(
      Effect.sync(() => {
        const onClick = (event: Event) => {
          if (event.target instanceof Element && event.target.closest("a")) popover.hidePopover();
        };
        popover.addEventListener("click", onClick);
        return onClick;
      }),
      (onClick) => Effect.sync(() => popover.removeEventListener("click", onClick)),
    );
    yield* Stream.runForEach(changes, () => Effect.sync(() => popover.hidePopover()));
    return Component.noop;
  }),
);

/**
 * The same navigation on narrow screens, behind a button.
 */
export const NavigationMenu = <M>(h: Html.H<M>, options: NavigationOptions) => [
  h.button
    .key("menu-button")
    .attrs({ type: "button", popovertarget: "navigation", "aria-label": "Menu" })
    .class(
      "-ml-2 grid size-9 shrink-0 cursor-pointer place-items-center rounded-[6px] text-muted transition-colors duration-150 hover:text-ink lg:hidden",
    )
    .children(Icon(h, "menu").class("size-5")),
  h.div
    .key("menu")
    .attrs({ id: "navigation", popover: "auto" })
    .class(
      "fixed inset-y-0 right-auto left-0 m-0 h-dvh max-h-none w-72 max-w-[85vw] border-r border-hair bg-canvas text-ink backdrop:bg-canvas/80 lg:hidden",
    )
    .onMount(
      CloseOnNavigation({
        path: options.page ? AppRoute.print(options.page) : AppRoute.Apps.href(),
      }),
    )
    .children(h.div.class("flex h-full flex-col px-2").children(Navigation(h, options))),
];
