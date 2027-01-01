// The tailnet destinations a stack declares for its App. The runner's fourth
// pass gives organismd App machines; every other Organism refuses them.
import { afterAll, describe, expect, test } from "bun:test";
import {
  DEPLOY_TIMEOUT,
  api,
  appFor,
  appMachines,
  attributes,
  expectSuccess,
  object,
  stack,
  stackSource,
  workerSource,
} from "./harness.ts";

// Api calls the Worker of another App, by its name, and a machine.
const source = (outbound: string) =>
  stackSource({
    preamble: `const reports = yield* Cloudflare.Worker("Reports", {
      main: "./worker.ts",
      compatibility: { date: "2026-09-01" },
    });`,
    workerProps: `organism: { outbound: ${outbound} },`,
    statements: "yield* Effect.succeed(reports);",
  });
const DECLARED = '[{ worker: reports.workerName }, { machine: "db", ports: [5432] }]';

describe.skipIf(!appMachines)("a stack's tailnet destinations", () => {
  const shop = stack({ "alchemy.run.ts": source(DECLARED), "worker.ts": workerSource("hello") });
  afterAll(() => shop.dispose(), DEPLOY_TIMEOUT);
  const recorded = async () => {
    const { name } = (await appFor(shop.stage))!;
    return (await object(`_organism/apps/${name}.json`)).deployed.outbound;
  };
  const generation = async () => {
    const { name } = (await appFor(shop.stage))!;
    return (await api("GET", `/apps/${name}`)).body.instances[0].generation;
  };

  test(
    "are kept with the Commit, and one taken away leaves it",
    async () => {
      expectSuccess("first deploy", await shop.deploy());
      const reports = (await attributes(shop.stage, "Reports")).workerName;
      expect(await recorded()).toEqual([{ worker: reports }, { machine: "db", ports: [5432] }]);
      // Reports stays an App of its own: a destination isn't a binding.
      expect((await appFor(shop.stage, "Reports"))!.name).toBe(reports);

      const first = await generation();
      expectSuccess("unchanged deploy", await shop.deploy());
      expect(await generation()).toBe(first);

      shop.write("alchemy.run.ts", source("[{ worker: reports.workerName }]"));
      expectSuccess("second deploy", await shop.deploy());
      expect(await recorded()).toEqual([{ worker: reports }]);

      shop.write("alchemy.run.ts", source("undefined"));
      expectSuccess("third deploy", await shop.deploy());
      expect(await recorded()).toBeUndefined();
    },
    DEPLOY_TIMEOUT,
  );

  test(
    "are refused in the plan when malformed",
    async () => {
      const plan = await stackOf('[{ machine: "db", ports: [] }]').plan();
      expect(plan.exitCode).not.toBe(0);
      expect(plan.output).toContain(
        "`organism.outbound[0]`: a `machine` needs at least one TCP port",
      );
    },
    DEPLOY_TIMEOUT,
  );
});

const stacks: ReturnType<typeof stack>[] = [];
const stackOf = (outbound: string) => {
  const made = stack({ "alchemy.run.ts": source(outbound), "worker.ts": workerSource("hello") });
  stacks.push(made);
  return made;
};
afterAll(() => Promise.all(stacks.map((made) => made.dispose())), DEPLOY_TIMEOUT);

test.skipIf(appMachines)(
  "an Organism without App machines refuses a stack's tailnet destinations",
  async () => {
    const plan = await stackOf('[{ machine: "db", ports: [5432] }]').plan();
    expect(plan.exitCode).not.toBe(0);
    expect(plan.output).toContain("`organism.outbound` needs an Organism with");
  },
  DEPLOY_TIMEOUT,
);
