import { Schema } from "effect";
import { Route } from "effect/ui";
import { pages } from "./docs-nav.ts";

export const AppRoute = Route.union({
  Home: Route.make("/"),
  Docs: Route.make("/docs"),
  Doc: Route.make("/docs/:slug", { params: { slug: Schema.Literals(pages.map((page) => page.slug)) } }),
  NotFound: Route.make("/*"),
});
export type AppRoute = typeof AppRoute.Type;
