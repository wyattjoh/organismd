import { Effect, Schema } from "effect";
import { Route } from "effect/ui";

export const Variant = Schema.Literals(["A", "B", "C"]);
export type Variant = typeof Variant.Type;

export const AppRoute = Route.union({
  Home: Route.make("/", {
    search: { variant: Variant.pipe(Schema.withDecodingDefaultKey(Effect.succeed("A" as const))) },
  }),
  NotFound: Route.make("/*"),
});
export type AppRoute = typeof AppRoute.Type;
