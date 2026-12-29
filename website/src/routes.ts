import { Route } from "effect/ui";

export const AppRoute = Route.union({
  Home: Route.make("/"),
  Docs: Route.make("/docs"),
  NotFound: Route.make("/*"),
});
export type AppRoute = typeof AppRoute.Type;
