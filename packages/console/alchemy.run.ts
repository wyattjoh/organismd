// Deploys the console to an Organism: its Worker, which serves `/api/live`,
// and the SPA it binds, a Vite Website Alchemy builds. Select an Organism
// Alchemy profile with --profile (or set ORGANISM_URL and
// ORGANISM_API_TOKEN). The first deploy takes an admin's API token, which mints
// the observer token the console runs on; the stack's State keeps it for later
// ones. Set ORGANISM_RUNTIME_TOKEN to bring an observer token instead. Leave
// ORGANISM_RUNTIME_URL unset to prefer the native private API binding when
// present; the token is a Brokered secret. The Worker is the
// App `console` (ORGANISM_CONSOLE_NAME overrides it), served on its `url`:
// its Tailscale Service, or its Node's loopback port on an Organism without
// Tailscale.
import * as Alchemy from "alchemy";
import * as Effect from "effect/Effect";
import * as Organism from "@wyattjoh/organism-alchemy";
import Console from "./src/worker.ts";

export default Alchemy.Stack(
  "OrganismConsole",
  { providers: Organism.providers(), state: Organism.state() },
  Effect.gen(function* () {
    const worker = yield* Console;
    return { name: Organism.attributesOf(worker).app, url: worker.url };
  }),
);
