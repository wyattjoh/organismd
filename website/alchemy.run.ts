import * as Cloudflare from "@alchemy.run/cloudflare";
import * as Alchemy from "alchemy";
import * as Effect from "effect/Effect";

export default Alchemy.Stack(
  "OrganismWebsite",
  { providers: Cloudflare.providers(), state: Cloudflare.state() },
  Effect.gen(function* () {
    const stage = yield* Alchemy.Stage;
    const website = yield* Cloudflare.Website.EffectUI("Website", {
      // Only prod takes the real domain; other stages get a workers.dev URL.
      ...(stage === "prod" ? { domain: "organismd.dev" } : {}),
      // The build also packs the repository's skills, so a change there deploys too.
      memo: { include: ["**/*", "../skills/**"], lockfile: true },
    });
    return { url: website.url };
  }),
);
