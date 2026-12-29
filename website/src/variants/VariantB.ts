// PROTOTYPE variant B, "Picture book": the story told one full-screen page at a time.
import { Schema } from "effect";
import { Mount, UiSchema } from "effect/ui";
import { Html } from "effect/ui/html";
import { Code, GITHUB, swap } from "../content.ts";
import { Mascot, type Tone } from "../Mascot.ts";
import { TurnPages } from "../mounts.ts";

const Message = UiSchema.TaggedEnum({
  ClickedPage: { page: Schema.Number },
  ChangedPage: { page: Schema.Number },
});

const titles = [
  "Cover", "One cell", "Many cells", "A jar each", "Moving in",
  "Growing", "Remembering", "Home and away", "The end",
];

const crowd: ReadonlyArray<readonly [left: number, bottom: number, size: number, tone: Tone]> = [
  [-6, 13, 21, "mint"], [9, 19, 17, "white"], [22, 14, 22, "purple"], [39, 20, 18, "mint"],
  [53, 14, 21, "white"], [68, 19, 19, "purple"], [83, 13, 23, "mint"],
  [-3, -9, 24, "purple"], [15, -7, 23, "mint"], [32, -10, 25, "white"], [50, -8, 24, "purple"],
  [67, -10, 24, "mint"], [84, -9, 25, "white"],
];

export const VariantB = Html.component({
  name: "VariantB",
  model: Schema.Struct({ page: Schema.Number }),
  message: Message,
}).make({
  init: () => ({ page: 0 }),
  update: {
    ClickedPage: ($, { page }) => $.evolve({ page }),
    ChangedPage: ($, { page }) => $.evolve({ page }),
  },
  view: (h, { page }) => {
    const last = titles.length - 1;
    const sheet = (n: number, name: string) =>
      h.section
        .key(name)
        .class("b-page", `b-${name}`, page === n && "open")
        .attr("aria-label", `Page ${n + 1}: ${titles[n]}`);
    const jar = (name: string, tone: Tone) =>
      h.div.class("jar").children(
        h.div.class("lid"),
        h.div.class("glass").children(Mascot(h, { uid: `b-jar-${name}`, tone })),
        h.span.class("tag").children(name),
      );
    return h.div.class("b").children(
      h.header.class("b-top").children(
        h.ol.attr("aria-label", "Pages").children(
          titles.map((title, n) =>
            h.li.key(title).children(
              h.button
                .attrs({
                  type: "button",
                  "aria-label": `Page ${n + 1}: ${title}`,
                  "aria-current": page === n ? "page" : undefined,
                })
                .on("click", Message.ClickedPage({ page: n })),
            ),
          ),
        ),
        h.a.class("button small").attr("href", GITHUB).children("GitHub"),
      ),
      h.main
        .class("b-book")
        .attrs({ tabindex: "0", "aria-label": "The story of Organism" })
        .onMount(
          TurnPages({ page }).pipe(Mount.map((page) => Message.ChangedPage({ page }))),
        )
        .children(
          sheet(0, "cover").children(
            h.div.class("words").children(
              h.h1("Organism"),
              h.p("Cloudflare’s primitives in your own homelab: a short story about running many apps on one host."),
            ),
            Mascot(h, { uid: "b-cover", label: "The Organism mascot, a round purple cell with one big eye" }),
          ),
          sheet(1, "cell").children(
            h.div.class("words").children(
              h.h2("I found a cell"),
              h.p(
                "It was celld: self-hosted, distributed Durable Objects, by the Deno team. I wanted Cloudflare’s primitives in my homelab, and this was a start.",
              ),
              h.p("But each celld fleet runs one app, and I have many."),
            ),
            Mascot(h, { uid: "b-cell" }),
          ),
          sheet(2, "many").children(
            h.div.class("words").children(
              h.h2("Many cells make an organism"),
              h.p(
                "So one daemon now looks after them all. I later rewrote it on workerd, the open-source runtime behind Cloudflare Workers.",
              ),
            ),
            h.div.class("b-crowd").attr("aria-hidden", "true").children(
              crowd.map(([left, bottom, size, tone], n) =>
                h.div
                  .key(`${n}`)
                  .style({ left: `${left}%`, bottom: `${bottom}%`, width: `${size}%` })
                  .children(Mascot(h, { uid: `b-crowd-${n}`, tone })),
              ),
            ),
          ),
          sheet(3, "jars").children(
            h.div.class("words").children(
              h.h2("Everyone gets a jar"),
              h.p(
                "Each app has its own workerd process, a Landlock sandbox and a memory limit. The sandbox needs Linux 7.1 or newer.",
              ),
            ),
            h.div.class("shelf").children(jar("shop", "purple"), jar("blog", "mint"), jar("api", "white")),
          ),
          sheet(4, "moving").children(
            h.div.class("words").children(
              h.h2("Moving in is easy"),
              h.p("Change the provider, keep the code. Then run ", h.code("alchemy deploy"), "."),
              Mascot(h, { uid: "b-moving", tone: "mint" }),
            ),
            Code(h, swap, "alchemy.run.ts, before and after"),
          ),
          sheet(5, "growing").children(
            h.div.class("pair").children(
              h.figure(Mascot(h, { uid: "b-old", tone: "white" }), h.figcaption("The old version")),
              h.figure(Mascot(h, { uid: "b-new" }), h.figcaption("The new version")),
            ),
            h.div.class("words").children(
              h.h2("New grows beside old"),
              h.p("A new version starts next to the old one, then takes over the traffic."),
            ),
          ),
          sheet(6, "bucket").children(
            h.div.class("words").children(
              h.h2("The bucket remembers"),
              h.p("State lives in your S3 bucket. If a host goes away, a replacement can restore from it."),
            ),
            h.div.class("pail").children(
              Mascot(h, { uid: "b-bucket", tone: "mint" }),
              h.div.class("pail-body").children(h.span("S3")),
            ),
          ),
          sheet(7, "home").children(
            h.div.class("house").children(
              h.div.class("roof"),
              h.div.class("walls").children(
                h.div.class("window").children(Mascot(h, { uid: "b-home" })),
                h.div.class("door"),
              ),
            ),
            h.div.class("words").children(
              h.h2("Stay home, or go out"),
              h.p(
                "Apps are private on your tailnet through Tailscale Services, at addresses like ",
                h.span.class("url").children("https://shop.your-tailnet.ts.net"),
                ". When you want visitors, open one up through Cloudflare Tunnel.",
              ),
              h.p("A live web console shows you who is home. It is read-only."),
            ),
          ),
          sheet(8, "end").children(
            h.div.class("words").children(
              h.h2("Now grow your own"),
              h.p(
                "Organism is a daemon, a CLI and an Alchemy provider. It runs Workers, Durable Objects, KV, D1, R2, Queues, Cron Triggers, static assets and service bindings. It does not run containers.",
              ),
              h.a.class("button").attr("href", GITHUB).children("Get Organism on GitHub"),
              h.p.class("fine").children(
                "By Wyatt. Built on workerd, Alchemy and Tailscale. MIT licensed. Not affiliated with Cloudflare.",
              ),
            ),
            Mascot(h, { uid: "b-end-1", class: "one" }),
            Mascot(h, { uid: "b-end-2", class: "two", tone: "white" }),
            Mascot(h, { uid: "b-end-3", class: "three" }),
          ),
        ),
      h.div.class("b-turn").children(
        h.button
          .class("button")
          .attr("type", "button")
          .disabled(page === 0)
          .on("click", Message.ClickedPage({ page: Math.max(0, page - 1) }))
          .children("Back"),
        h.button
          .class("button")
          .attr("type", "button")
          .on("click", Message.ClickedPage({ page: page === last ? 0 : page + 1 }))
          .children(page === last ? "Read again" : page === 0 ? "Open the book" : "Turn the page"),
      ),
    );
  },
});
