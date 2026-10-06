import * as Alchemy from "alchemy";
import * as Cloudflare from "alchemy/Cloudflare";
import * as Effect from "effect/Effect";
import * as Organism from "../../../src/index.ts";

export default Alchemy.Stack(
  "ProfileTest",
  { providers: Organism.providers(), state: Organism.state() },
  Effect.gen(function* () {
    const connection = yield* Organism.credentials().pipe(Effect.orDie);
    const worker = yield* Cloudflare.Worker("Worker", {
      main: new URL("./plain-worker.ts", import.meta.url).pathname,
      env: { ORGANISM_URL: connection.url, ORGANISM_API_TOKEN: connection.token },
    });
    const app = yield* Organism.App("App", { worker, hosts: ["profile.localhost"] });
    return { name: app.name };
  }),
);
