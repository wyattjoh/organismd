// An App with a machine of its own on the tailnet. The runner's fourth pass
// runs this file against an organismd with `tailscale.appMachines` on; every
// other pass skips here.
import { afterAll, describe, expect, test } from "bun:test";
import {
  DEPLOY_TIMEOUT,
  ORGANISM,
  api,
  appMachines,
  attributes,
  expectSuccess,
  pollUntil,
  stack,
  tailscaleService,
  workerSource,
} from "./harness.ts";

describe.skipIf(!appMachines)("the tags of an App's machine", () => {
  /**
   * A stack whose Worker `Api` binds `Greeter`, each with the given
   * `organism.tailscale` settings.
   */
  const source = (apiSettings: string, greeterSettings: string) => `
import * as Alchemy from "alchemy";
import * as Cloudflare from "@alchemy.run/cloudflare";
import * as Effect from "effect/Effect";
import * as Organism from ${JSON.stringify(ORGANISM)};

export default Alchemy.Stack(
  "OrganismTest",
  { providers: Organism.providers(), state: Organism.state() },
  Effect.gen(function* () {
    const greeter = yield* Cloudflare.Worker("Greeter", {
      main: "./greeter.ts",
      compatibility: { date: "2026-09-01" },
      organism: { tailscale: { ${greeterSettings} } },
    });
    const api = yield* Cloudflare.Worker("Api", {
      main: "./api.ts",
      compatibility: { date: "2026-09-01" },
      env: { GREETER: greeter },
      organism: { tailscale: { ${apiSettings} } },
    });
    return { app: Organism.attributesOf(api).app };
  }),
);
`;
  const shop = stack({
    "alchemy.run.ts": source(`tags: ["tag:api"]`, `tags: ["tag:greeter"]`),
    "api.ts": workerSource("hello"),
    "greeter.ts": workerSource("greetings"),
  });
  afterAll(() => shop.dispose(), DEPLOY_TIMEOUT);

  let name = "";
  let greeter = "";
  const machine = async () => (await api("GET", `/apps/${name}`)).body.machine;
  const expectServing = async (tags: string[]) => {
    const expected = { name, state: "serving", tags, error: null, restarts: 0 };
    const seen = await pollUntil(
      machine,
      (seen) => seen?.state === "serving" && JSON.stringify(seen.tags) === JSON.stringify(tags),
      { timeoutMs: 30_000, intervalMs: 250 },
    );
    expect(seen).toMatchObject(expected);
    // The other Worker's tags stay its Service's.
    expect((await tailscaleService(`svc:${greeter}`))?.tags).toEqual(["tag:greeter"]);
    return seen;
  };

  test(
    "are the primary Worker's without any of the App's",
    async () => {
      expectSuccess("alchemy deploy", await shop.deploy());
      name = (await attributes(shop.stage, "Api")).workerName;
      greeter = (await attributes(shop.stage, "Greeter")).workerName;
      await expectServing(["tag:api"]);
    },
    DEPLOY_TIMEOUT,
  );

  test(
    "are set and changed by any member, on the same machine",
    async () => {
      const { pid } = await machine();
      for (const tag of ["tag:shop", "tag:store"]) {
        shop.write(
          "alchemy.run.ts",
          source("", `tags: ["tag:greeter"], appTags: [${JSON.stringify(tag)}]`),
        );
        const plan = await shop.plan();
        expectSuccess("alchemy plan", plan);
        expect(plan.output).toContain("[Greeter] update");
        expect(plan.output).not.toContain("replace");
        expectSuccess("alchemy deploy", await shop.deploy());
        expect((await expectServing([tag])).pid).toBe(pid);
      }
      const plan = await shop.plan();
      expectSuccess("alchemy plan", plan);
      expect(plan.output).toContain("Plan: no changes");
    },
    DEPLOY_TIMEOUT,
  );

  test(
    "are refused at plan time when they conflict or aren't tags",
    async () => {
      const refused = async (stack: string, why: string) => {
        shop.write("alchemy.run.ts", stack);
        const run = await shop.plan();
        expect(run.exitCode).not.toBe(0);
        expect(run.output).toContain(why);
      };
      const set = `appTags: ["tag:store"]`;
      await refused(source(`appTags: ["tag:other"]`, set), "Workers Greeter and Api set");
      await refused(source(`tags: ["tag:api"]`, set), "but Api, the App's primary Worker, sets");
      await refused(source(`appTags: ["store"]`, ""), '"store" is not a tag');
      expect((await machine()).tags).toEqual(["tag:store"]);
    },
    DEPLOY_TIMEOUT,
  );
});
