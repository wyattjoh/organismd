// PROTOTYPE variant B, "Sticker sheet": dress an app in primitives and read its code.
import { Schema } from "effect";
import { UiSchema } from "effect/ui";
import { Html } from "effect/ui/html";
import { Code, GITHUB } from "../content.ts";
import { Mascot } from "../Mascot.ts";
import { Glyph, stack, stickers } from "./stickers.ts";

const StickerId = Schema.Literals(stickers.map(({ id }) => id));

const Message = UiSchema.TaggedEnum({
  ToggledSticker: { id: StickerId },
  PickedHost: { home: Schema.Boolean },
});

// Where each sticker lands on the mascot, in percent: a regular ring that
// clears its eye and its arms.
const spots: Record<string, readonly [x: number, y: number]> = {
  do: [19.5, 37],
  kv: [80.5, 37],
  r2: [19.5, 63],
  cron: [80.5, 63],
  d1: [37, 19.5],
  queues: [63, 19.5],
  assets: [37, 80.5],
  bindings: [63, 80.5],
};

export const VariantB = Html.component({
  name: "VariantB",
  model: Schema.Struct({ on: Schema.Array(StickerId), home: Schema.Boolean }),
  message: Message,
}).make({
  init: () => ({ on: ["do", "kv", "r2", "cron"] as const, home: true }),
  update: {
    ToggledSticker: ($, { id }) =>
      $.evolve({ on: (on) => (on.includes(id) ? on.filter((other) => other !== id) : [...on, id]) }),
    PickedHost: ($, { home }) => $.evolve({ home }),
  },
  view: (h, { on, home }) =>
    h.div.class("b").children(
      h.main(
        h.section.class("b-intro split").children(
          h.h1("Stick Cloudflare’s primitives on your own host"),
          h.p.class("lead").children(
            "Organism runs your Workers apps in your homelab, many on one machine. Dress this one and watch its code.",
          ),
        ),
        h.section.class("b-bench").children(
          h.div.class("b-make").children(
            h.div.class("b-tray").attrs({ role: "group", "aria-label": "Primitives" }).children(
              stickers.map(({ id, name }) =>
                h.button
                  .key(id)
                  .attrs({ type: "button", "aria-pressed": `${on.includes(id)}` })
                  .on("click", Message.ToggledSticker({ id }))
                  .children(Glyph(h, id), h.span(name)),
              ),
            ),
            h.div.class("b-mat").children(
              h.div.class("b-model").children(
                Mascot(h, { uid: "b-model", label: "Your app, wearing the primitives it uses" }),
                on.map((id) => {
                  const [x, y] = spots[id]!;
                  return h.div
                    .key(id)
                    .class("b-stuck")
                    .style({ left: `${x}%`, top: `${y}%` })
                    .children(Glyph(h, id));
                }),
              ),
            ),
          ),
          h.div.class("b-file").children(
            h.div.class("b-switch").attrs({ role: "group", "aria-label": "Where it deploys" }).children(
              h.button
                .attrs({ type: "button", "aria-pressed": `${!home}` })
                .on("click", Message.PickedHost({ home: false }))
                .children("Cloudflare"),
              h.button
                .attrs({ type: "button", "aria-pressed": `${home}` })
                .on("click", Message.PickedHost({ home: true }))
                .children("Your homelab"),
            ),
            Code(h, stack(on, home), "alchemy.run.ts"),
            h.p.class("b-run").children(
              h.code("alchemy deploy"),
              h.span.attr("role", "status").children(
                home ? "puts it in your homelab." : "puts it on Cloudflare. Same code.",
              ),
            ),
          ),
        ),
        h.section.class("b-sheet").attr("aria-label", "What you get").children(
          h.article.class("s wide with-art").children(
            h.div(
              h.h2("One app, one process"),
              h.p(
                "Each app gets its own workerd process, a Landlock sandbox and a memory limit. The sandbox needs Linux 7.1 or newer.",
              ),
            ),
            h.div.class("b-art").attr("aria-hidden", "true").children(
              Mascot(h, { uid: "b-t1" }),
              Mascot(h, { uid: "b-t2", tone: "violet" }),
              Mascot(h, { uid: "b-t3", tone: "dusk" }),
            ),
          ),
          h.article.class("s").children(
            h.h2("Private by address"),
            h.p("Tailscale Services put each app on your tailnet."),
            h.p.class("url").children("https://shop.your-tailnet.ts.net"),
          ),
          h.article.class("s").children(
            h.h2("Public when you choose"),
            h.p("Give an app a public address through Cloudflare Tunnel."),
          ),
          h.article.class("s wide with-art").children(
            h.div(
              h.h2("New beside old"),
              h.p("A new version starts next to the old one, then takes over the traffic."),
            ),
            h.div.class("b-art").attr("aria-hidden", "true").children(
              Mascot(h, { uid: "b-old", tone: "dusk" }),
              Mascot(h, { uid: "b-new" }),
            ),
          ),
          h.article.class("s").children(
            h.h2("State in your S3 bucket"),
            h.p("A replacement host restores from the bucket and your secrets identity key."),
          ),
          h.article.class("s").children(
            h.h2("Look, don’t touch"),
            h.p("The live web console is read-only."),
          ),
          h.article.class("s").children(h.h2("No containers"), h.p("They are not supported.")),
          h.article.class("s wide").children(
            h.h2("Many cells make an organism"),
            h.p(
              "I found celld, self-hosted and distributed Durable Objects by the Deno team, and wanted Cloudflare’s primitives in my homelab. Each celld fleet runs one app, so I needed many cells: hence the name.",
            ),
            h.p("I later rewrote it on workerd, the open-source runtime behind Cloudflare Workers."),
            h.p.class("sign").children("Wyatt"),
          ),
          h.article.class("s").children(
            h.h2("Take one home"),
            h.p("A daemon, a CLI and an Alchemy provider. MIT licensed."),
            h.a.class("button").attr("href", GITHUB).children("Get it on GitHub"),
          ),
        ),
      ),
    ),
});
