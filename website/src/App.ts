// PROTOTYPE. Question: what should Organism's homepage look like in the Petri
// style? Two variants on one route, switched with ?variant=A or B.
import { Schema } from "effect";
import { Command, Head, Router, UiSchema } from "effect/ui";
import { Html, HtmlHead, HtmlSubscription } from "effect/ui/html";
import { Footer, Header } from "./Frame.ts";
import { ShowPage } from "./mounts.ts";
import { PrototypeSwitcher, showSwitcher, step } from "./PrototypeSwitcher.ts";
import { AppRoute } from "./routes.ts";
import { SwapTheme } from "./theme.ts";
import { VariantA } from "./variants/VariantA.ts";
import { VariantB } from "./variants/VariantB.ts";

export const AppMessage = UiSchema.TaggedEnum({
  ChangedRoute: { route: AppRoute },
  TurnedVariant: { by: Schema.Literals([1, -1]) },
  SwappedTheme: {},
});

export const App = Html.component({
  name: "App",
  props: Schema.Struct({ route: AppRoute }),
  model: Schema.Struct({ route: AppRoute }),
  message: AppMessage,
}).make({
  init: ($) => ({ route: $.props.route }),
  update: {
    ChangedRoute: ($, { route }) => $.evolve({ route }),
    TurnedVariant: ($, { by }) => {
      const { route } = $.model;
      if (route._tag !== "Home") return $.model;
      return $.run(
        Router.patchSearch(
          AppRoute,
          route,
          { variant: step(route.search.variant, by) },
          { scroll: true },
        ).pipe(Command.asNoop),
      );
    },
    SwappedTheme: ($) => $.run(SwapTheme.make()),
  },
  subscriptions: ({ model }) => [
    Router.subscription(AppRoute, model.route, (route) => AppMessage.ChangedRoute({ route })),
    showSwitcher &&
      HtmlSubscription.onDocument("keydown", ({ key, editable, alt, ctrl, meta }) => {
        if (editable || alt || ctrl || meta) return undefined;
        if (key === "ArrowLeft") return AppMessage.TurnedVariant({ by: -1 });
        if (key === "ArrowRight") return AppMessage.TurnedVariant({ by: 1 });
        return undefined;
      }),
  ],
  head: ({ model }) => [
    Head.title(
      model.route._tag === "Home"
        ? "Organism: Cloudflare's primitives in your own homelab"
        : "Page not found",
    ),
    HtmlHead.lang("en"),
  ],
  view: (h, { route }) =>
    h.div.class("root").onMount(ShowPage()).children(
      Header(h, { swapped: AppMessage.SwappedTheme() }),
      route._tag === "NotFound"
        ? h.main.class("missing").children(
            h.h1("Nothing grows here."),
            h.p(h.a.attr("href", AppRoute.Home.href()).children("Go to the homepage")),
          )
        : route.search.variant === "A"
          ? VariantA(h, { key: "A" })
          : VariantB(h, { key: "B" }),
      Footer(h),
      route._tag === "Home" &&
        showSwitcher &&
        PrototypeSwitcher(h, {
          variant: route.search.variant,
          turned: (by) => AppMessage.TurnedVariant({ by }),
        }),
    ),
});
