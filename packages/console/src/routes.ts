import * as Schema from "effect/Schema";
import { Route } from "effect/ui";

// Every page of an App carries the picked Worker, so moving between them keeps
// it. Without one the Overview opens the primary Worker and Logs shows every Worker.
// The Metrics page's range rides along; without one it is 24 hours.
const appPage = {
  params: { app: Schema.String },
  search: {
    worker: Schema.optional(Schema.String),
    range: Schema.optional(Schema.String),
  },
};

/**
 * The console's pages, each with a path of its own, so the browser's back and
 * forward move between them and a link or a reload shows the same page.
 */
export const AppRoute = Route.union({
  Apps: Route.make("/"),
  AppOverview: Route.make("/apps/:app", appPage),
  AppDeploys: Route.make("/apps/:app/deploys", appPage),
  AppMetrics: Route.make("/apps/:app/metrics", appPage),
  AppLogs: Route.make("/apps/:app/logs", appPage),
  AppInstances: Route.make("/apps/:app/instances", appPage),
  AppStatusJson: Route.make("/apps/:app/json", appPage),
  AppConfigJson: Route.make("/apps/:app/json/config", appPage),
  NotFound: Route.make("/*"),
});

/**
 * Decoded type of {@link AppRoute}.
 */
export type AppRoute = typeof AppRoute.Type;

/**
 * A page of one App.
 */
export type AppPage = Exclude<AppRoute, { readonly _tag: "Apps" | "NotFound" }>;
