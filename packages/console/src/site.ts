// The console's SPA: this package's Vite project, built by Alchemy. It has
// no Worker Service of its own; the console Worker serves it through its
// `SITE` service binding, beside `/api/live`.
import * as Cloudflare from "@alchemy.run/cloudflare";
import { fileURLToPath } from "node:url";

export default Cloudflare.Website.Vite("ConsoleSite", {
  // The package's own directory, whichever directory deploys the stack.
  rootDir: fileURLToPath(new URL("..", import.meta.url)),
  assets: { notFoundHandling: "single-page-application" },
  workersDev: false,
});
