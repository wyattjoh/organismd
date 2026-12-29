import type { Html } from "effect/ui/html";
import { GITHUB, link } from "./content.ts";
import { Mascot } from "./Mascot.ts";
import { docPath, first } from "./docs-nav.ts";
import { AppRoute } from "./routes.ts";

export const Header = <M>(h: Html.H<M>, options: { readonly swapped: M }) =>
  h.header.class("top").children(
    h.a.class("wordmark").attr("href", AppRoute.Home.href()).children(Mascot(h, { uid: "logo", small: true }), "Organism"),
    h.div.class("top-links").children(
      h.a.attr("href", docPath(first.slug)).children("Docs"),
      h.a.attr("href", GITHUB).children("GitHub"),
      h.button
        .class("theme")
        .attrs({ type: "button", "aria-label": "Switch between dark and light", title: "Dark or light" })
        .on("click", options.swapped)
        .children(
          h.svg.attrs({ viewBox: "0 0 24 24", "aria-hidden": "true" }).children(
            h.path.class("sun").attrs({
              d: "M8 12a4 4 0 1 0 8 0a4 4 0 1 0-8 0M12 3v2M12 19v2M3 12h2M19 12h2M5.6 5.6 7 7M17 17l1.4 1.4M5.6 18.4 7 17M17 7l1.4-1.4",
            }),
            h.path.class("moon").attrs({ d: "M20 14.5A8.5 8.5 0 0 1 9.5 4a8.5 8.5 0 1 0 10.5 10.5z" }),
          ),
        ),
    ),
  );

export const Footer = <M>(h: Html.H<M>) =>
  h.footer.class("foot").children(
    h.p(link(h, "Built on workerd, Alchemy and Tailscale. MIT licensed. Not affiliated with Cloudflare.")),
    h.div.class("foot-links").children(
      h.a.attr("href", "/llms.txt").attr("rel", "external").children("llms.txt"),
      h.a.attr("href", GITHUB).children("github.com/wyattjoh/organismd"),
    ),
  );
