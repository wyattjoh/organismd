# Organism website: Petri (prototype)

A throwaway prototype for the Organism homepage, meant for organismd.dev. It answers one question: what should the page look like in the Petri style (near-black, calm, the mascot as the brightest thing on it)?

One route holds two variants: `/?variant=A` (The dish) and `/?variant=B` (Sticker sheet). The bar at the bottom, or the left and right arrow keys, switches between them. The bar shows in development and when `VITE_PROTOTYPE=1` is set at build time.

```sh
bun install
bun run preview    # build with the switcher, serve on http://127.0.0.1:5301
bun run dev        # Vite dev server on the same port
bun run typecheck
bun run deploy     # real Cloudflare, with your Alchemy profile; no switcher
```

- **Theme:** dark by default. The header button swaps to light and keeps the choice in `localStorage`; the script in `index.html` applies it before the first paint. Both palettes are at the top of `src/styles.css`.
- **Type:** Paper Mono for everything, with ligatures off in code.
- **Mascot:** `src/Mascot.ts` draws it from `public/brand/organism-on-dark.svg`, and from `organism-small.svg` in the header. The light theme hides the lilac keyline. `vite.config.ts` reads both files at build time, so replacing them, with the same ids, changes every mascot.
- **Motion:** only in answer to a click, plus a blink now and then. Reduced motion turns both off.

When a variant wins, rewrite it properly and delete the other one and `src/PrototypeSwitcher.ts`.
