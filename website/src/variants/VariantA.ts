// PROTOTYPE variant A, "The dish": a scrolling page led by a living petri dish.
import { Effect, Schema } from "effect";
import { Command, UiSchema } from "effect/ui";
import { Html } from "effect/ui/html";
import { Code, GITHUB, swap } from "../content.ts";
import { Mascot, type Tone } from "../Mascot.ts";
import { divide, names, start } from "./dish.ts";
import { Glyph } from "./stickers.ts";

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
  ClickedDeploy: {},
  CompletedWait: {},
});

const Wait = Command.make("Wait", { args: { ms: Schema.Number } }, ({ ms }) =>
  Effect.sleep(ms).pipe(Effect.as(Message.CompletedWait())),
);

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

const anatomy = [
  { side: "left", part: "The skin", text: "A Landlock sandbox keeps each app away from the others. It needs Linux 7.1 or newer." },
  { side: "left", part: "The body", text: "Every app gets a workerd process of its own." },
  { side: "left", part: "The size", text: "A memory limit sets how big an app may grow." },
  { side: "right", part: "The eye", text: "A live web console watches what is running. It is read-only." },
  { side: "right", part: "The arms", text: "Apps are private on your tailnet through Tailscale Services, and public through Cloudflare Tunnel when you choose." },
  { side: "right", part: "The memory", text: "State lives in your S3 bucket. A replacement host restores from it and your secrets identity key." },
] as const;

export const VariantA = Html.component({
  name: "VariantA",
  model: Schema.Struct({
    cells: Schema.Array(Cell),
    version: Schema.Number,
    deploy: Schema.Literals(["idle", "starting", "taking over"]),
  }),
  message: Message,
}).make({
  init: () => ({ cells: start, version: 1, deploy: "idle" as const }),
  update: {
    ClickedCell: ($, { id }) => $.evolve({ cells: (cells) => divide(cells, id) }),
    ClickedStartOver: ($) => $.evolve({ cells: start }),
    ClickedDeploy: ($) =>
      $.model.deploy === "idle"
        ? $.evolve({ deploy: "starting" }).run(Wait.make({ ms: 1700 }))
        : $.model,
    CompletedWait: ($) =>
      $.model.deploy === "starting"
        ? $.evolve({ deploy: "taking over" }).run(Wait.make({ ms: 1700 }))
        : $.evolve({ deploy: "idle", version: (version) => version + 1 }),
  },
  view: (h, { cells, version, deploy }) => {
    const newest = cells.at(-1)!;
    const full = cells.length === names.length;
    const serving = deploy === "taking over" ? version + 1 : version;
    const shown = deploy === "idle" ? [version] : [version, version + 1];
    return h.div.class("a").children(
      h.main(
        h.section.class("a-hero").children(
          h.div.class("a-pitch").children(
            h.h1("Cloudflare’s primitives in your own homelab"),
            h.p.class("lead").children(
              "Organism runs many Workers apps side by side on one host. It is a daemon, a CLI and an Alchemy provider.",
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
                cells.length === 3
                  ? "Three apps, one host. Click a cell to divide it."
                  : full
                    ? "Twelve apps, one host. The dish is full, but yours may be bigger."
                    : `${newest.name} moved in. It has its own workerd process, at https://${newest.name}.your-tailnet.ts.net`,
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
          h.div(h.h2("What grows here"), h.p("Containers are not supported.")),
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
          Code(h, swap, "alchemy.run.ts, before and after"),
        ),
        h.section.class("a-anatomy").children(
          h.h2("Anatomy of an app"),
          h.div.class("a-figure").children(
            Mascot(h, { uid: "a-anatomy", label: "The Organism mascot, a round purple cell with one big eye" }),
            h.dl(
              anatomy.map(({ side, part, text }) =>
                h.div.key(part).class(side).children(h.dt(part), h.dd(text)),
              ),
            ),
          ),
        ),
        h.section.class("a-deploy split").children(
          h.div.children(
            h.h2("New versions grow beside the old one"),
            h.p("The old version keeps serving until the new one is ready. Then the traffic moves over."),
            h.button
              .class("button")
              .attrs({ type: "button", "aria-disabled": `${deploy !== "idle"}` })
              .on("click", Message.ClickedDeploy())
              .children(deploy === "idle" ? `Deploy version ${version + 1}` : "Deploying"),
          ),
          h.div.class("a-stage").children(
            h.div.class("a-traffic", serving % 2 === 0 && "right").children(
              h.span("Traffic"),
              h.i.class("to-left"),
              h.i.class("to-right"),
            ),
            shown.map((v) =>
              h.div
                .key(`v${v}`)
                .class("a-version", v % 2 === 0 && "right", v > version && "young", v < serving && "leaving")
                .children(
                  Mascot(h, {
                    uid: `a-v${v}`,
                    tone: v % 2 === 0 ? "violet" : "purple",
                    asleep: v > version && deploy === "starting",
                  }),
                  h.span.class("tag").children(`version ${v}`),
                ),
            ),
            h.p.attr("role", "status").children(
              deploy === "idle"
                ? `Version ${version} serves all the traffic.`
                : deploy === "starting"
                  ? `Version ${version + 1} is starting. Version ${version} still serves.`
                  : `Version ${version + 1} is ready and takes over.`,
            ),
          ),
        ),
        h.section.class("a-story split").children(
          h.h2("Why it is called Organism"),
          h.div(
            h.p(
              "I found celld, self-hosted and distributed Durable Objects by the Deno team, and wanted Cloudflare’s primitives in my homelab. Each celld fleet runs one app, so I needed many cells. Many cells make an organism.",
            ),
            h.p(
              "I later rewrote it on workerd, the open-source runtime behind Cloudflare Workers. The name stayed.",
            ),
            h.p.class("sign").children("Wyatt"),
          ),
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
