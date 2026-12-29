import { Schema } from "effect";
import { Component, Head, Router, UiSchema } from "effect/ui";
import { Html, HtmlHead } from "effect/ui/html";
import { docPath, first, pages } from "./docs-nav.ts";
import { Footer, Header } from "./Frame.ts";
import { Home } from "./Home.ts";
import { AppRoute } from "./routes.ts";
import { SwapTheme } from "./theme.ts";

export const AppMessage = UiSchema.TaggedEnum({
  ChangedRoute: { route: AppRoute },
  SwappedTheme: {},
});

// The docs' text is large, so it loads only with the docs.
const Docs = Component.lazy("Docs", () => import("./Docs.ts").then((module) => module.Docs));

const SITE = "https://organismd.dev";
const HOME = {
  path: "/",
  title: "Organism: Cloudflare's primitives in your own homelab",
  description: "Run many Cloudflare Workers apps side by side on one host you own.",
  image: "home",
};

/** The docs page a route shows, if any. */
const docOf = (route: AppRoute) =>
  route._tag === "Docs"
    ? first
    : route._tag === "Doc"
      ? pages.find(({ slug }) => slug === route.params.slug)
      : undefined;

/** What a page is called, and what a link to it shows when it is shared. */
const cardOf = (route: AppRoute) => {
  const doc = docOf(route);
  if (doc === undefined) return route._tag === "Home" ? HOME : undefined;
  return { path: docPath(doc.slug), title: `${doc.label}: Organism docs`, description: doc.about, image: "docs" };
};

const share = ({ path, title, description, image }: typeof HOME) => {
  return [
    HtmlHead.meta({ name: "description", content: description }),
    HtmlHead.link({ rel: "canonical", href: `${SITE}${path}` }),
    HtmlHead.meta({ property: "og:type", content: "website" }),
    HtmlHead.meta({ property: "og:site_name", content: "Organism" }),
    HtmlHead.meta({ property: "og:url", content: `${SITE}${path}` }),
    HtmlHead.meta({ property: "og:title", content: title }),
    HtmlHead.meta({ property: "og:description", content: description }),
    HtmlHead.meta({ property: "og:image", content: `${SITE}/social/${image}.png` }),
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
  head: ({ model }) => {
    const card = cardOf(model.route);
    return [Head.title(card?.title ?? "Page not found"), HtmlHead.lang("en"), ...(card === undefined ? [] : share(card))];
  },
  view: (h, { route }) => {
    const doc = docOf(route);
    return h.div.class("root").children(
      Header(h, { swapped: AppMessage.SwappedTheme() }),
      doc !== undefined
        ? Docs(h, {
            key: doc.slug,
            props: { slug: doc.slug },
            fallback: (result) =>
              h.main.class("missing").children(result._tag === "Failure" ? h.p("Couldn't load the docs. Try reloading the page.") : ""),
          })
        : route._tag === "Home"
          ? Home(h, { key: "home" })
          : h.main.class("missing").children(
              h.h1("Nothing grows here."),
              h.p(h.a.attr("href", AppRoute.Home.href()).children("Go to the homepage")),
            ),
      Footer(h),
    );
  },
});
