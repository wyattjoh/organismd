// The homepage: a living petri dish, what it can run, and the code change.
import { Schema } from "effect";
import { UiSchema } from "effect/ui";
import { Html } from "effect/ui/html";
import { Diff, GITHUB, link, swap } from "./content.ts";
import { Mascot, type Tone } from "./Mascot.ts";
import { divide, names, start } from "./dish.ts";
import { Glyph } from "./Glyph.ts";

const Cell = Schema.Struct({
  id: Schema.Number,
  name: Schema.String,
  x: Schema.Number,
  y: Schema.Number,
  r: Schema.Number,
  fromX: Schema.Number,
  fromY: Schema.Number,
});

const Message = UiSchema.TaggedEnum({
  ClickedCell: { id: Schema.Number },
  ClickedStartOver: {},
});

const tones: ReadonlyArray<Tone> = ["purple", "violet", "dusk"];

const works = [
  { id: "worker", name: "Workers" },
  { id: "do", name: "Durable Objects" },
  { id: "kv", name: "KV" },
  { id: "d1", name: "D1" },
  { id: "r2", name: "R2" },
  { id: "queues", name: "Queues" },
  { id: "cron", name: "Cron Triggers" },
  { id: "assets", name: "Static assets" },
  { id: "bindings", name: "Service bindings" },
] as const;

export const Home = Html.component({
  name: "Home",
  model: Schema.Struct({
    cells: Schema.Array(Cell),
  }),
  message: Message,
}).make({
  init: () => ({ cells: start }),
  update: {
    ClickedCell: ($, { id }) => $.evolve({ cells: (cells) => divide(cells, id) }),
    ClickedStartOver: ($) => $.evolve({ cells: start }),
  },
  view: (h, { cells }) => {
    const newest = cells.at(-1)!;
    const full = cells.length === names.length;
    return h.div.class("a").children(
      h.main(
        h.section.class("a-hero").children(
          h.div.class("a-pitch").children(
            h.h1("Cloudflare’s primitives in your own homelab"),
            h.p.class("lead").children(
              link(
                h,
                "Organism runs many Workers apps side by side on one host. It is a daemon, a CLI and an Alchemy provider.",
              ),
            ),
            h.a.class("button").attr("href", GITHUB).children("Get Organism on GitHub"),
          ),
          h.div.class("a-dish-wrap").children(
            h.div.class("a-dish").children(
              cells.map((cell) =>
                h.button
                  .key(cell.name)
                  .class("a-cell", cell.id > 2 && "born")
                  .attrs({
                    type: "button",
                    "aria-label": full ? cell.name : `${cell.name}: divide this cell`,
                  })
                  .style({
                    left: `${50 + cell.x * 50}%`,
                    top: `${50 + cell.y * 50}%`,
                    // The cell's circle holds the whole drawing, arms included, so
                    // neighbours never overlap.
                    width: `${(cell.r * 100) / 0.76}%`,
                    "--from-x": `${50 + cell.fromX * 50}%`,
                    "--from-y": `${50 + cell.fromY * 50}%`,
                  })
                  .on("click", Message.ClickedCell({ id: cell.id }))
                  .children(
                    Mascot(h, { uid: `a-cell-${cell.id}`, tone: tones[cell.id % 3]! }),
                  ),
              ),
              // The name tags are a layer of their own, so no cell covers one.
              h.div.class("a-tags").attr("aria-hidden", "true").children(
                cells.map((cell) =>
                  h.span
                    .key(cell.name)
                    .class("tag", cell.id > 2 && "born", cell.id > 2 && cell === newest && "live")
                    .style({
                      left: `${50 + cell.x * 50}%`,
                      top: `${50 + (cell.y + cell.r * 0.6) * 50}%`,
                    })
                    .children(cell.name),
                ),
              ),
            ),
            h.div.class("a-caption").children(
              h.p.attr("aria-live", "polite").children(
                link(
                  h,
                  cells.length === 3
                    ? "Three apps, one host. Click a cell to divide it."
                    : full
                      ? "Twelve apps, one host. The dish is full, but yours may be bigger."
                      : `${newest.name} moved in. It has its own workerd process, at https://${newest.name}.your-tailnet.ts.net`,
                ),
              ),
              cells.length > 3 &&
                h.button
                  .class("link")
                  .attr("type", "button")
                  .on("click", Message.ClickedStartOver())
                  .children("Start over"),
            ),
          ),
        ),
        h.section.class("a-works split").children(
          h.div(h.h2("What grows here"), h.p("Containers are not supported yet.")),
          h.ul(works.map(({ id, name }) => h.li.key(id).children(Glyph(h, id), name))),
        ),
        h.section.class("a-code split").children(
          h.div(
            h.h2("Change the provider, keep the code"),
            h.p(
              "Your Workers stay as they are. Import Organism, swap the providers and the state, then run ",
              h.code("alchemy deploy"),
              ".",
            ),
          ),
          Diff(h, swap, "alchemy.run.ts"),
        ),
        h.section.class("a-end").children(
          h.div.class("a-crowd").attr("aria-hidden", "true").children(
            [0, 1, 2, 3, 4, 5, 6].map((n) => Mascot(h, { uid: `a-end-${n}`, tone: tones[n % 3]! })),
          ),
          h.a.class("button").attr("href", GITHUB).children("Get Organism on GitHub"),
        ),
      ),
    );
  },
});
