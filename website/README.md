# Organism website

The Organism homepage, meant for organismd.dev: a petri dish whose cells divide when clicked, the supported primitives, and the provider change.

```sh
bun install
bun run preview    # build, serve on http://127.0.0.1:5301
bun run dev        # Vite dev server on the same port
bun run typecheck
bun run deploy --stage prod   # organismd.dev, with your Alchemy profile
```

- **Theme:** dark by default. The header button swaps to light and keeps the choice in `localStorage`; the script in `index.html` applies it before the first paint. Both palettes are at the top of `src/styles.css`.
- **Type:** Paper Mono for everything, with ligatures off in code.
- **Mascot:** `src/Mascot.ts` draws it from `public/brand/organism-on-dark.svg`, and from `organism-small.svg` in the header. The light theme hides the lilac keyline. `vite.config.ts` reads both files at build time, so replacing them, with the same ids, changes every mascot.
- **Motion:** only in answer to a click, plus a blink now and then. Reduced motion turns both off.
- **Docs:** each page is `docs/<slug>.md`, listed in `src/docs-nav.ts`, which orders the sidebar. The Markdown plugin fails the build on syntax it does not support. Write the web page for people, and put limits, edge cases and internals between `<!-- agents -->` and `<!-- /agents -->`, on lines of their own or inside a paragraph: only the `.md` version and `llms-full.txt` show them.
- **Agents:** `agents.ts` writes `/llms.txt`, `/llms-full.txt` (the docs and every skill with its references), each docs page as `.md`, and `/.well-known/agent-skills/` at build time. The skills are the repository's own `skills/`, so edit them there. The dev server doesn't serve these files; use `bun run preview`.

## Deploy from CI

`.github/workflows/website.yml` checks every pull request that touches `website/` or `skills/`. On `main` it also deploys `organismd.dev`, after such a change and after every release, once these are set:

1. Deploy once from your own machine, which creates Alchemy's state store in the Cloudflare account.
2. Add the repository secrets `CLOUDFLARE_ACCOUNT_ID` and `CLOUDFLARE_API_TOKEN`.
3. Set the repository variables `DEPLOY_WEBSITE` to `true` and `DEPLOY_WEBSITE_FORGE` to `github`.
