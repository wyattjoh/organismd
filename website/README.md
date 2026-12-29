# Organism website

The Organism homepage, meant for organismd.dev: a petri dish whose cells divide when clicked, the supported primitives, and the provider change.

```sh
bun install
bun run preview    # build, serve on http://127.0.0.1:5301
bun run dev        # Vite dev server on the same port
bun run typecheck
bun run deploy     # real Cloudflare, with your Alchemy profile
```

- **Theme:** dark by default. The header button swaps to light and keeps the choice in `localStorage`; the script in `index.html` applies it before the first paint. Both palettes are at the top of `src/styles.css`.
- **Type:** Paper Mono for everything, with ligatures off in code.
- **Mascot:** `src/Mascot.ts` draws it from `public/brand/organism-on-dark.svg`, and from `organism-small.svg` in the header. The light theme hides the lilac keyline. `vite.config.ts` reads both files at build time, so replacing them, with the same ids, changes every mascot.
- **Motion:** only in answer to a click, plus a blink now and then. Reduced motion turns both off.
