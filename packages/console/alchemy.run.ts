// Deploys the console as an App on an Organism. Build the SPA first (`bun run
// deploy` does both), selecting an Organism Alchemy profile with --profile
// (or setting ORGANISM_URL and ORGANISM_API_TOKEN). CONSOLE_HOST names the
// Host to claim. The profile's URL must reach organismd's TCP API from both
// the deploy machine and the Organism's Nodes; the token is a Brokered secret.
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
