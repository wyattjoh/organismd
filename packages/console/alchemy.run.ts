// Deploys the console as an App on an Organism. Build the SPA first (`bun run
// deploy` does both), with ORGANISM_URL and ORGANISM_API_TOKEN set and
// CONSOLE_HOST naming the Host to claim. The Worker reads both at runtime
// too, so ORGANISM_URL must reach organismd's TCP API from the Organism's
// Nodes; the token travels as a Brokered secret.
import * as Alchemy from "alchemy";
import * as Effect from "effect/Effect";
import * as Organism from "@wyattjoh/organism-alchemy";
import Console from "./src/worker.ts";

export default Alchemy.Stack(
  "OrganismConsole",
  { providers: Organism.providers(), state: Organism.state() },
  Effect.gen(function* () {
    const app = yield* Organism.App("ConsoleApp", {
      name: "console",
      worker: yield* Console,
      hosts: [process.env.CONSOLE_HOST ?? "console.localhost"],
    });
    return { name: app.name, url: app.url };
  }),
);
