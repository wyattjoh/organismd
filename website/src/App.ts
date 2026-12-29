import { Schema } from "effect";
import { Head, Router, UiSchema } from "effect/ui";
import { Html, HtmlHead } from "effect/ui/html";
import { Docs } from "./Docs.ts";
import { Footer, Header } from "./Frame.ts";
import { Home } from "./Home.ts";
import { AppRoute } from "./routes.ts";
import { SwapTheme } from "./theme.ts";

export const AppMessage = UiSchema.TaggedEnum({
  ChangedRoute: { route: AppRoute },
  SwappedTheme: {},
});

const SITE = "https://organismd.dev";
const cards = {
  home: {
    path: "/",
    title: "Organism: Cloudflare's primitives in your own homelab",
    description: "Run many Cloudflare Workers apps side by side on one host you own.",
  },
  docs: {
    path: "/docs",
    title: "Organism docs: deploy with Alchemy",
    description: "Install the package, write a stack, and deploy it to your own host.",
  },
} as const;

/** What a link to the page shows when it is shared. */
const share = (page: keyof typeof cards) => {
  const { path, title, description } = cards[page];
  return [
    HtmlHead.meta({ name: "description", content: description }),
    HtmlHead.link({ rel: "canonical", href: `${SITE}${path}` }),
    HtmlHead.meta({ property: "og:type", content: "website" }),
    HtmlHead.meta({ property: "og:site_name", content: "Organism" }),
    HtmlHead.meta({ property: "og:url", content: `${SITE}${path}` }),
    HtmlHead.meta({ property: "og:title", content: title }),
    HtmlHead.meta({ property: "og:description", content: description }),
    HtmlHead.meta({ property: "og:image", content: `${SITE}/social/${page}.png` }),
    HtmlHead.meta({ property: "og:image:width", content: "1200" }),
    HtmlHead.meta({ property: "og:image:height", content: "630" }),
    HtmlHead.meta({ name: "twitter:card", content: "summary_large_image" }),
  ];
};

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
        : model.route._tag === "Docs"
          ? "Organism docs: deploy with Alchemy"
          : "Page not found",
    ),
    HtmlHead.lang("en"),
    ...(model.route._tag === "NotFound" ? [] : share(model.route._tag === "Docs" ? "docs" : "home")),
  ],
  view: (h, { route }) =>
    h.div.class("root").children(
      Header(h, { swapped: AppMessage.SwappedTheme() }),
      route._tag === "NotFound"
        ? h.main.class("missing").children(
            h.h1("Nothing grows here."),
            h.p(h.a.attr("href", AppRoute.Home.href()).children("Go to the homepage")),
          )
        : route._tag === "Docs"
          ? Docs(h)
          : Home(h, { key: "home" }),
      Footer(h),
    ),
});
