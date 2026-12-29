# Organism website: Petri (prototype)

A throwaway prototype. It answers one question: what should Organism's homepage look like in the Petri style (flat fills, ink outlines, the mascot as the star)?

One route holds three variants: `/?variant=A` (The dish), `/?variant=B` (Picture book) and `/?variant=C` (Sticker sheet). The bar at the bottom, or the left and right arrow keys, switches between them. The bar shows in development and when `VITE_PROTOTYPE=1` is set at build time.

```sh
bun install
bun run preview    # build with the switcher, serve on http://127.0.0.1:5301
bun run dev        # Vite dev server on the same port
bun run typecheck
bun run deploy     # real Cloudflare, with your Alchemy profile; no switcher
```

`src/Mascot.ts` draws the mascot from `public/brand/organism.svg`, and from `organism-small.svg` at logo size. `vite.config.ts` reads both at build time. Replace the files, keeping their ids, to change every mascot.

When a variant wins, rewrite it properly and delete the other two and `src/PrototypeSwitcher.ts`.
