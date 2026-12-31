// The website's line glyphs (website/src/Glyph.ts), with a few of the
// console's own in the same hand, sized for a card's header.
import type { Html } from "effect/ui/html";

type Shape = readonly [fill: "violet" | "purple" | "panel" | "none", d: string];

const oval = (cx: number, cy: number, rx: number, ry: number) =>
  `M${cx - rx} ${cy}a${rx} ${ry} 0 1 0 ${rx * 2} 0a${rx} ${ry} 0 1 0 ${-rx * 2} 0z`;

const ART = {
  worker: [["violet", "M27 5 11 27h11l-3 16 18-24H26z"]],
  do: [
    ["purple", "M24 6 40 15v18L24 42 8 33V15z"],
    ["violet", "M24 6 40 15 24 24 8 15z"],
    ["none", "M24 24v18"],
  ],
  kv: [
    ["none", "M22 24h20v8M34 24v7"],
    ["violet", oval(15, 24, 9, 9)],
    ["panel", oval(15, 24, 3, 3)],
  ],
  d1: [
    ["purple", "M9 13v22c0 4 7 7 15 7s15-3 15-7V13z"],
    ["none", "M9 24c0 4 7 7 15 7s15-3 15-7"],
    ["violet", oval(24, 13, 15, 7)],
  ],
  r2: [
    ["violet", "M8 14l5 25c5 4 17 4 22 0l5-25z"],
    ["panel", oval(24, 14, 16, 6)],
  ],
  queue: [
    ["violet", oval(10, 24, 6, 6)],
    ["purple", oval(24, 24, 6, 6)],
    ["panel", oval(38, 24, 6, 6)],
  ],
  cron: [
    ["panel", oval(24, 24, 18, 18)],
    ["none", "M24 13v11l8 5"],
  ],
  assets: [
    ["panel", "M10 6h19l9 9v27H10z"],
    ["violet", "M29 6v9h9z"],
    ["none", "M16 25h16M16 33h10"],
  ],
  service: [
    ["none", "M18 24h12"],
    ["violet", oval(12, 24, 8, 8)],
    ["purple", oval(36, 24, 8, 8)],
  ],
  // The console's own.
  env: [
    [
      "none",
      "M18 8c-6 0-6 4-6 8s-1 8-6 8c5 0 6 4 6 8s0 8 6 8M30 8c6 0 6 4 6 8s1 8 6 8c-5 0-6 4-6 8s0 8-6 8",
    ],
    ["violet", oval(24, 24, 3, 3)],
  ],
  requests: [
    ["panel", oval(24, 24, 18, 18)],
    ["violet", oval(24, 24, 8, 18)],
    ["none", "M6 24h36"],
  ],
  fleet: [
    ["purple", "M7 8h34v13H7z"],
    ["violet", "M7 27h34v13H7z"],
    ["none", "M14 14.5h4M14 33.5h4"],
  ],
} satisfies Record<string, readonly Shape[]>;

/**
 * What a {@link Glyph} can draw.
 */
export type GlyphId = keyof typeof ART;

const FILL: Record<Shape[0], string> = {
  violet: "fill-violet/35",
  purple: "fill-purple/75",
  panel: "fill-canvas",
  none: "fill-none",
};

/**
 * A decorative glyph for a Cloudflare primitive or a part of an App.
 */
export const Glyph = <M>(h: Html.H<M>, id: GlyphId, size: "size-4" | "size-5" = "size-5") =>
  h.svg
    .class("shrink-0 stroke-soft stroke-[2.75]", size)
    .attrs({
      viewBox: "0 0 48 48",
      "stroke-linejoin": "round",
      "stroke-linecap": "round",
      "aria-hidden": "true",
    })
    .children(ART[id].map(([fill, d]) => h.path.attr("d", d).class(FILL[fill])));
