import * as Cloudflare from "@alchemy.run/cloudflare";
import * as Alchemy from "alchemy";
import * as Effect from "effect/Effect";
import * as Organism from "../../../src/index.ts";

export default Alchemy.Stack(
  "WorkerdCommitTest",
  { providers: Organism.providers(), state: Alchemy.inMemoryState() },
  Effect.gen(function* () {
    const worker = yield* Cloudflare.Worker("Worker", {
      main: new URL("./plain-worker.ts", import.meta.url).pathname,
    });
    return { url: worker.url };
  }),
);
