// Deploys the console as an App on an Organism. Build the SPA first (`bun run
// deploy` does both), selecting an Organism Alchemy profile with --profile
// (or setting ORGANISM_URL and ORGANISM_API_TOKEN). ORGANISM_RUNTIME_URL
// overrides the profile URL for the Organism's Nodes only; the token is a
// Brokered secret. The console is served on its App's `url`: its Tailscale
// Service, or its Node's loopback port on an Organism without Tailscale.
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
    });
    return { name: app.name, url: app.url };
  }),
);
