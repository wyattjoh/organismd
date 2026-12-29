import { readFileSync } from "node:fs";
import { plugin as htmlServer } from "effect/ui/html/HtmlServerVite";
import { defineConfig } from "vite";

// The build prerenders the pages in `src/entry.server.ts` and emits a server
// handler for every other request.
const brand = (name: string) =>
  JSON.stringify(readFileSync(new URL(`./public/brand/${name}.svg`, import.meta.url), "utf8"));

export default defineConfig({
  define: {
    __ORGANISM_SVG__: brand("organism-on-dark"),
    __ORGANISM_SMALL_SVG__: brand("organism-small"),
  },
  build: { outDir: "dist/client" },
  plugins: [htmlServer({ entry: "/src/entry.server.ts", serverOutDir: "dist/server" })],
});
