// A deploy changes and deletes only Apps its stack manages, whatever App the
// state names: a Worker's recorded App that someone else owns is left alone,
// and one of the stack's own that no stack manages, from before leased
// creates, is bound to it only with `--adopt`. A deploy whose state is kept
// elsewhere holds no Stack lease to bind one to, and needs no such thing.
import { afterAll, beforeAll, describe, expect, test } from "bun:test";
import {
  api,
  appFor,
  attributes,
  DEPLOY_TIMEOUT,
  expectSuccess,
  serve,
  stack,
  stackSource,
  unique,
  workerSource,
} from "./harness.ts";

/**
 * Writes Worker rows into the test stack's state in `stage`, by FQN, under a
 * Stack lease of its own.
 */
const writeRows = async (stage: string, rows: Record<string, unknown>) => {
  const stageRoute = `/state/stacks/OrganismTest/stages/${stage}`;
  const lease = await api("POST", `${stageRoute}/lease`, { holder: "the test" });
  expect(lease.status).toBe(201);
  const leased = { "Organism-Stack-Lease": lease.body.token };
  try {
    for (const [fqn, row] of Object.entries(rows)) {
      const written = await api("PUT", `${stageRoute}/resources/${fqn}`, row, leased);
      expect(written.status).toBe(200);
    }
  } finally {
    await api("DELETE", `${stageRoute}/lease`, undefined, leased);
  }
};

const rowOf = async (stage: string, fqn: string) =>
  (await api("GET", `/state/stacks/OrganismTest/stages/${stage}/resources/${fqn}`)).body;

describe("a Worker row naming an App no stack manages", () => {
  const victim = unique("operator").replace(/[^a-z0-9]+/g, "-");
  // Without a Service, so no label its own App holds stands in the way.
  const files = {
    "alchemy.run.ts": stackSource({ workerProps: "workersDev: false," }),
    "worker.ts": workerSource("v1"),
  };
  const changed = stack(files);
  const removed = stack(files);
  beforeAll(async () => {
    expect((await api("POST", "/apps", { name: victim, owner: "operator" })).status).toBe(201);
  });
  afterAll(async () => {
    await Promise.all([changed.dispose(), removed.dispose()]);
    await api("DELETE", `/apps/${victim}`);
  }, DEPLOY_TIMEOUT);

  const untouched = async () => {
    const { status, body } = await api("GET", `/apps/${victim}`);
    expect(status).toBe(200);
    expect(body).toMatchObject({ owner: "operator", version: null, deleting: false });
    expect(body.managedBy ?? null).toBeNull();
  };
  /**
   * The row of the Worker `Api`, under `fqn` and naming the App `victim`.
   */
  const naming = (row: any, fqn: string) => ({
    ...row,
    fqn,
    logicalId: fqn,
    attr: { ...row.attr, organism: { ...row.attr.organism, app: victim } },
  });

  test(
    "never makes a deploy Commit to it, even with --adopt",
    async () => {
      expectSuccess("alchemy deploy", await changed.deploy());
      const row = await rowOf(changed.stage, "Api");
      await writeRows(changed.stage, { Api: naming(row, "Api") });
      changed.write("worker.ts", workerSource("v2"));
      for (const args of [[], ["--adopt"]]) {
        const refused = await changed.deploy(undefined, ...args);
        expect(refused.exitCode).not.toBe(0);
        expect(refused.output).toContain(`App ${victim}, which operator owns`);
        await untouched();
      }
      await writeRows(changed.stage, { Api: row });
      expectSuccess("alchemy deploy", await changed.deploy());
      expect(await serve(changed.stage)).toEqual({ status: 200, body: "v2" });
    },
    DEPLOY_TIMEOUT,
  );

  test(
    "is dropped from the state without deleting it, by a deploy and by a destroy",
    async () => {
      expectSuccess("alchemy deploy", await removed.deploy());
      const ghost = naming(await rowOf(removed.stage, "Api"), "Ghost");
      for (const run of [() => removed.deploy(), () => removed.destroy()]) {
        await writeRows(removed.stage, { Ghost: ghost });
        const ran = await run();
        expectSuccess("alchemy", ran);
        await untouched();
        expect(ran.output).toContain(`App ${victim}`);
        expect(await attributes(removed.stage, "Ghost")).toBeUndefined();
      }
      expect(await appFor(removed.stage)).toBeUndefined();
    },
    DEPLOY_TIMEOUT,
  );
});

describe("a stack's own App that no stack manages", () => {
  const shop = stack({
    "alchemy.run.ts": stackSource({}),
    "worker.ts": workerSource("v1"),
  });
  afterAll(() => shop.dispose(), DEPLOY_TIMEOUT);

  test(
    "is changed only once a deploy with --adopt binds it",
    async () => {
      expectSuccess("alchemy deploy", await shop.deploy());
      const { name, owner } = (await appFor(shop.stage))!;
      // Create it again as an operator would, under no lease.
      expect((await api("DELETE", `/apps/${name}`)).status).toBe(204);
      expect((await api("POST", "/apps", { name, owner })).status).toBe(201);

      shop.write("worker.ts", workerSource("v2"));
      const refused = await shop.deploy();
      expect(refused.exitCode).not.toBe(0);
      expect(refused.output).toContain(`App ${name}, which no stack manages`);
      expect(refused.output).toContain("--adopt");
      expect((await api("GET", `/apps/${name}`)).body.version).toBeNull();

      // Binding needs no other change to the stack.
      shop.write("worker.ts", workerSource("v1"));
      expectSuccess("alchemy deploy --adopt", await shop.deploy(undefined, "--adopt"));
      const bound = (await appFor(shop.stage))!;
      expect(bound).toMatchObject({
        name,
        owner,
        managedBy: { stack: "OrganismTest", stage: shop.stage },
      });

      shop.write("worker.ts", workerSource("v2"));
      expectSuccess("alchemy deploy", await shop.deploy());
      expect(await serve(shop.stage)).toEqual({ status: 200, body: "v2" });
      expectSuccess("alchemy destroy", await shop.destroy());
      expect((await api("GET", `/apps/${name}`)).status).toBe(404);
    },
    DEPLOY_TIMEOUT,
  );
});

describe("a stack keeping its state outside the Organism", () => {
  const shop = stack({
    "alchemy.run.ts": stackSource({}).replace("Organism.state()", "Alchemy.localState()"),
    "worker.ts": workerSource("v1"),
  });
  afterAll(() => shop.dispose(), DEPLOY_TIMEOUT);

  test(
    "changes and deletes its App, which no stack manages, without --adopt",
    async () => {
      expectSuccess("alchemy deploy", await shop.deploy());
      const { name, managedBy } = (await appFor(shop.stage))!;
      expect(managedBy ?? null).toBeNull();

      shop.write("worker.ts", workerSource("v2"));
      expectSuccess("alchemy deploy", await shop.deploy());
      expect(await serve(shop.stage)).toEqual({ status: 200, body: "v2" });

      expectSuccess("alchemy destroy", await shop.destroy());
      expect((await api("GET", `/apps/${name}`)).status).toBe(404);
    },
    DEPLOY_TIMEOUT,
  );
});
