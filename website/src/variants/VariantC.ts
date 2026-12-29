// PROTOTYPE variant C, "Sticker sheet": dress an app in primitives and read its code.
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

// Where each sticker lands on the mascot, in percent, clear of its eye.
const spots: Record<string, readonly [x: number, y: number, turn: number]> = {
  do: [22, 31, -12],
  kv: [77, 27, 10],
  d1: [43, 16, 8],
  r2: [22, 62, 6],
  queues: [84, 50, -8],
  cron: [77, 72, 12],
  assets: [37, 80, -10],
  bindings: [58, 84, 5],
};

export const VariantC = Html.component({
  name: "VariantC",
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
    h.div.class("c").children(
      h.header.class("c-top").children(
        h.span.class("wordmark").children("Organism"),
        h.a.class("button small").attr("href", GITHUB).children("GitHub"),
      ),
      h.main(
        h.section.class("c-bench").children(
          h.div.class("c-make").children(
            h.h1("Stick Cloudflare’s primitives on your own host"),
            h.p.class("lead").children(
              "Organism runs your Workers apps in your homelab, many on one machine. Dress this one and watch its code.",
            ),
            h.div.class("c-model").children(
              Mascot(h, {
                uid: "c-model",
                tone: home ? "purple" : "white",
                label: "Your app, wearing the primitives it uses",
              }),
              on.map((id) => {
                const [x, y, turn] = spots[id]!;
                return h.div
                  .key(id)
                  .class("c-stuck")
                  .style({ left: `${x}%`, top: `${y}%`, "--turn": `${turn}deg` })
                  .children(Glyph(h, id));
              }),
            ),
            h.div.class("c-tray").attrs({ role: "group", "aria-label": "Primitives" }).children(
              stickers.map(({ id, name }) =>
                h.button
                  .key(id)
                  .attrs({ type: "button", "aria-pressed": `${on.includes(id)}` })
                  .on("click", Message.ToggledSticker({ id }))
                  .children(Glyph(h, id), h.span(name)),
              ),
            ),
          ),
          h.div.class("c-file").children(
            h.div.class("c-switch").attrs({ role: "group", "aria-label": "Where it deploys" }).children(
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
            h.p.class("c-run").children(
              h.code("alchemy deploy"),
              h.span.attr("role", "status").children(
                home ? "puts it in your homelab." : "puts it on Cloudflare. Same code.",
              ),
            ),
          ),
        ),
        h.section.class("c-sheet").attr("aria-label", "What you get").children(
          h.article.class("s s-own").children(
            h.h2("One app, one process"),
            h.p("Each app gets its own workerd process, a Landlock sandbox and a memory limit. The sandbox needs Linux 7.1 or newer."),
            h.div.class("trio").attr("aria-hidden", "true").children(
              Mascot(h, { uid: "c-t1" }),
              Mascot(h, { uid: "c-t2", tone: "white" }),
              Mascot(h, { uid: "c-t3" }),
            ),
          ),
          h.article.class("s s-tail").children(
            h.h2("Private by address"),
            h.p("Tailscale Services put each app on your tailnet."),
            h.p.class("url").children("https://shop.your-tailnet.ts.net"),
          ),
          h.article.class("s s-tunnel").children(
            h.h2("Public when you choose"),
            h.p("Through Cloudflare Tunnel."),
          ),
          h.article.class("s s-roll").children(
            h.h2("New beside old"),
            h.p("A new version starts next to the old one, then takes over the traffic."),
            h.div.class("duo").attr("aria-hidden", "true").children(
              Mascot(h, { uid: "c-old", tone: "white" }),
              Mascot(h, { uid: "c-new", tone: "mint" }),
            ),
          ),
          h.article.class("s s-bucket").children(
            Glyph(h, "r2"),
            h.h2("State in your S3 bucket"),
            h.p("A replacement host can restore from it."),
          ),
          h.article.class("s s-console").children(
            h.h2("Look, don’t touch"),
            h.p("The live web console is read-only."),
            Mascot(h, { uid: "c-console", tone: "white" }),
          ),
          h.article.class("s s-no").children(h.h2("No containers"), h.p("They are not supported.")),
          h.article.class("s s-story").children(
            h.h2("Many cells make an organism"),
            h.p(
              "I found celld, self-hosted and distributed Durable Objects by the Deno team, and wanted Cloudflare’s primitives in my homelab. Each celld fleet runs one app, so I needed many cells: hence the name. I later rewrote it on workerd, the open-source runtime behind Cloudflare Workers.",
            ),
            h.p.class("sign").children("Wyatt"),
          ),
          h.article.class("s s-get").children(
            Mascot(h, { uid: "c-get" }),
            h.div(
              h.h2("Take one home"),
              h.p("A daemon, a CLI and an Alchemy provider. MIT licensed."),
              h.a.class("button").attr("href", GITHUB).children("Get Organism on GitHub"),
            ),
          ),
        ),
      ),
      h.footer.class("c-foot").children(
        h.p("Built on workerd, Alchemy and Tailscale. Not affiliated with Cloudflare."),
      ),
    ),
});
