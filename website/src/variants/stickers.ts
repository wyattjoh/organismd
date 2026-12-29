import type { Html } from "effect/ui/html";
import type { CodeLine } from "../content.ts";

export const stickers = [
  { id: "do", name: "Durable Objects" },
  { id: "kv", name: "KV" },
  { id: "d1", name: "D1" },
  { id: "r2", name: "R2" },
  { id: "queues", name: "Queues" },
  { id: "cron", name: "Cron Triggers" },
  { id: "assets", name: "Static assets" },
  { id: "bindings", name: "Service bindings" },
] as const;
export type StickerId = (typeof stickers)[number]["id"];

type Shape = readonly [fill: "violet" | "purple" | "panel" | "none", d: string];
const oval = (cx: number, cy: number, rx: number, ry: number) =>
  `M${cx - rx} ${cy}a${rx} ${ry} 0 1 0 ${rx * 2} 0a${rx} ${ry} 0 1 0 ${-rx * 2} 0z`;

const art: Record<StickerId | "worker", ReadonlyArray<Shape>> = {
  worker: [["violet", "M27 5 11 27h11l-3 16 18-24H26z"]],
  do: [["purple", "M24 6 40 15v18L24 42 8 33V15z"], ["violet", "M24 6 40 15 24 24 8 15z"], ["none", "M24 24v18"]],
  kv: [["none", "M22 24h20v8M34 24v7"], ["violet", oval(15, 24, 9, 9)], ["panel", oval(15, 24, 3, 3)]],
  d1: [["purple", "M9 13v22c0 4 7 7 15 7s15-3 15-7V13z"], ["none", "M9 24c0 4 7 7 15 7s15-3 15-7"], ["violet", oval(24, 13, 15, 7)]],
  r2: [["violet", "M8 14l5 25c5 4 17 4 22 0l5-25z"], ["panel", oval(24, 14, 16, 6)]],
  queues: [["violet", oval(10, 24, 6, 6)], ["purple", oval(24, 24, 6, 6)], ["panel", oval(38, 24, 6, 6)]],
  cron: [["panel", oval(24, 24, 18, 18)], ["none", "M24 13v11l8 5"]],
  assets: [["panel", "M10 6h19l9 9v27H10z"], ["violet", "M29 6v9h9z"], ["none", "M16 25h16M16 33h10"]],
  bindings: [["none", "M18 24h12"], ["violet", oval(12, 24, 8, 8)], ["purple", oval(36, 24, 8, 8)]],
};

export const Glyph = <M>(h: Html.H<M>, id: StickerId | "worker") =>
  h.svg.class("glyph").attrs({ viewBox: "0 0 48 48", "aria-hidden": "true" }).children(
    ...art[id].map(([fill, d]) =>
      h.path.attrs({ d, class: `fill-${fill}` } as Record<string, string>),
    ),
  );

/** alchemy.run.ts for an app with these stickers on it. */
export const stack = (on: ReadonlyArray<StickerId>, home: boolean): ReadonlyArray<CodeLine> => {
  const has = (id: StickerId) => on.includes(id);
  const provider = home ? "Organism" : "Cloudflare";
  const changed = (text: string): CodeLine => (home ? { text, kind: "new" } : { text });
  const env = [
    has("do") && 'CART: Cloudflare.DurableObject("Cart"),',
    has("kv") && 'CACHE: yield* Cloudflare.KV.Namespace("Cache"),',
    has("d1") && 'DB: yield* Cloudflare.D1.Database("Database"),',
    has("r2") && 'PHOTOS: yield* Cloudflare.R2.Bucket("Photos"),',
    has("queues") && 'ORDERS: yield* Cloudflare.Queues.Queue("Orders"),',
    has("bindings") && "BILLING: yield* Billing,",
  ].filter((text) => text !== false);
  const plain = (...texts: ReadonlyArray<string | false>): ReadonlyArray<CodeLine> =>
    texts.filter((text) => text !== false).map((text) => ({ text }));
  return [
    ...plain(
      'import * as Alchemy from "alchemy";',
      'import * as Cloudflare from "@alchemy.run/cloudflare";',
      'import * as Effect from "effect/Effect";',
    ),
    ...(home ? [changed('import * as Organism from "@wyattjoh/organism-alchemy";')] : []),
    ...plain(
      "",
      has("bindings") && 'const Billing = Cloudflare.Worker("Billing", {',
      has("bindings") && '  main: "./billing.ts",',
      has("bindings") && "});",
      has("bindings") && "",
      "export default Alchemy.Stack(",
      '  "Shop",',
      "  {",
    ),
    changed(`    providers: ${provider}.providers(),`),
    changed(`    state: ${provider}.state(),`),
    ...plain(
      "  },",
      "  Effect.gen(function* () {",
      '    const shop = yield* Cloudflare.Worker("Shop", {',
      '      main: "./shop.ts",',
      has("assets") && '      assets: "./public",',
      has("cron") && '      crons: ["0 * * * *"],',
      env.length > 0 && "      env: {",
      ...env.map((text) => `        ${text}`),
      env.length > 0 && "      },",
      "    });",
      "    return { url: shop.url };",
      "  }),",
      ");",
    ),
  ];
};
