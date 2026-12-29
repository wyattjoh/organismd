import { Schema } from "effect";
import { Head, Router, UiSchema } from "effect/ui";
import { Html, HtmlHead } from "effect/ui/html";
import { Footer, Header } from "./Frame.ts";
import { Home } from "./Home.ts";
import { AppRoute } from "./routes.ts";
import { SwapTheme } from "./theme.ts";

export const AppMessage = UiSchema.TaggedEnum({
  ChangedRoute: { route: AppRoute },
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
    SwappedTheme: ($) => $.run(SwapTheme.make()),
  },
  subscriptions: ({ model }) => [
    Router.subscription(AppRoute, model.route, (route) => AppMessage.ChangedRoute({ route })),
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
    h.div.class("root").children(
      Header(h, { swapped: AppMessage.SwappedTheme() }),
      route._tag === "NotFound"
        ? h.main.class("missing").children(
            h.h1("Nothing grows here."),
            h.p(h.a.attr("href", AppRoute.Home.href()).children("Go to the homepage")),
          )
        : Home(h, { key: "home" }),
      Footer(h),
    ),
});
