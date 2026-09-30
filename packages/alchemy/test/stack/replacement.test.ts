import { expect, test } from "bun:test";
import { readFileSync } from "node:fs";
import path from "node:path";
import {
  api,
  appFor,
  appsFor,
  expectSuccess,
  holdingProxy,
  ingress,
  keys,
  ORGANISM,
  stack,
  unique,
} from "./harness.ts";

// A deploy starts Nodes and waits for every one to serve the new Version.
const DEPLOY_TIMEOUT = 240_000;

const bindingsWorker = readFileSync(
  path.join(import.meta.dirname, "fixtures/bindings-worker.ts"),
  "utf8",
);

/**
 * A stack deploying the bindings Worker, which keeps a Durable Object counter
 * and a D1 table in its App's Prefix, as the App `id` on `host`, with `name`
 * pinning its name and `pipe` applied to its declaration.
 */
const shopSource = (host: string, options: { id?: string; name?: string; pipe?: string } = {}) => `
import * as Alchemy from "alchemy";
import * as Effect from "effect/Effect";
import * as Organism from ${JSON.stringify(ORGANISM)};
import Api from "./worker.ts";

export default Alchemy.Stack(
  "OrganismTest",
  { providers: Organism.providers(), state: Organism.state() },
  Effect.gen(function* () {
    yield* Organism.App(${JSON.stringify(options.id ?? "Shop")}, {
      worker: yield* Api,
      hosts: [${JSON.stringify(host)}],
      ${options.name === undefined ? "" : `name: ${JSON.stringify(options.name)},`}
    })${options.pipe ? `.pipe(${options.pipe})` : ""};
  }),
);
`;

test(
  "a Replacement cuts the Host over to a new App with a fresh Prefix and deletes only the old one",
  async () => {
    const host = `${unique("replace")}.test`;
    const before = unique("replace");
    // The old name is a string prefix of the new one, so deleting the old
    // Prefix must stop at its own path segment.
    const after = `${before}-next`;
    const shop = stack({
      "alchemy.run.ts": shopSource(host, { name: before }),
      "worker.ts": bindingsWorker,
    });
    // Holds the old App's delete, which Alchemy runs after creating its
    // replacement, so both Apps claim the Host meanwhile.
    const proxy = holdingProxy({
      hold: (method, pathname) => method === "DELETE" && pathname === `/apps/${before}`,
    });
    try {
      expectSuccess("alchemy deploy", await shop.deploy());
      expect((await appFor(host))?.name).toBe(before);
      expect(await ingress(host, "/do")).toEqual({ status: 200, body: "count 1" });
      expect(await ingress(host, "/do")).toEqual({ status: 200, body: "count 2" });
      expect(await ingress(host, "/d1")).toEqual({ status: 200, body: "visits 1" });
      const old = await keys(before);
      expect(old).not.toBeEmpty();

      // Pinning another name replaces the App.
      shop.write("alchemy.run.ts", shopSource(host, { name: after }));
      const replacing = shop.startDeploy(proxy.env);
      await Promise.race([
        proxy.held,
        replacing.done.then((run) => {
          throw new Error(`alchemy deploy ended before deleting the old App:\n${run.output}`);
        }),
      ]);

      // Both Apps claim the Host, and Ingress routes it to the new one,
      // which sees none of the old App's data.
      expect((await appsFor(host)).map((app) => app.name)).toEqual([before, after]);
      const { body: status } = await api("GET", "/status");
      expect(status.hostConflicts).toContainEqual({ host, apps: [before, after], winner: after });
      expect(await ingress(host, "/do")).toEqual({ status: 200, body: "count 1" });
      expect(await ingress(host, "/d1")).toEqual({ status: 200, body: "visits 1" });
      expect((await keys(after)).filter((key) => old.includes(key))).toEqual([]);

      proxy.release();
      expectSuccess("replacing alchemy deploy", await replacing.done);
      expect((await api("GET", `/apps/${before}`)).status).toBe(404);
      expect(await keys(before)).toBeEmpty();
      // The new App and its data are untouched.
      expect((await appsFor(host)).map((app) => app.name)).toEqual([after]);
      expect(await keys(after)).not.toBeEmpty();
      expect(await ingress(host, "/do")).toEqual({ status: 200, body: "count 2" });
      expect(await ingress(host, "/d1")).toEqual({ status: 200, body: "visits 2" });

      expectSuccess("alchemy destroy", await shop.destroy());
      expect((await api("GET", `/apps/${after}`)).status).toBe(404);
      expect(await keys(after)).toBeEmpty();
    } finally {
      proxy.stop();
      await shop.dispose();
    }
  },
  DEPLOY_TIMEOUT,
);

test(
  "a renamedFrom rename keeps the App, its Prefix and its data",
  async () => {
    const host = `${unique("rename")}.test`;
    const shop = stack({
      "alchemy.run.ts": shopSource(host),
      "worker.ts": bindingsWorker,
    });
    try {
      expectSuccess("alchemy deploy", await shop.deploy());
      const original = (await appFor(host))!.name;
      expect(original).toStartWith("organismtest-shop-");
      expect(await ingress(host, "/do")).toEqual({ status: 200, body: "count 1" });

      shop.write(
        "alchemy.run.ts",
        shopSource(host, { id: "Store", pipe: `Alchemy.renamedFrom("Shop")` }),
      );
      expectSuccess("alchemy deploy after the rename", await shop.deploy());
      expect((await appsFor(host)).map((app) => app.name)).toEqual([original]);
      expect(await ingress(host, "/do")).toEqual({ status: 200, body: "count 2" });

      // New code on the renamed App still Commits to the same App.
      shop.write("worker.ts", bindingsWorker.replace('"sent"', '"queued"'));
      expectSuccess("alchemy deploy with new code", await shop.deploy());
      expect((await appsFor(host)).map((app) => app.name)).toEqual([original]);
      expect(await ingress(host, "/queue")).toEqual({ status: 200, body: "queued" });
      expect(await ingress(host, "/do")).toEqual({ status: 200, body: "count 3" });

      expectSuccess("alchemy destroy", await shop.destroy());
      expect((await api("GET", `/apps/${original}`)).status).toBe(404);
      expect(await keys(original)).toBeEmpty();
    } finally {
      await shop.dispose();
    }
  },
  DEPLOY_TIMEOUT,
);
