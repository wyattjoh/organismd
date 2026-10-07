import { expect, test } from "bun:test";
import { existsSync } from "node:fs";
import path from "node:path";
import {
  api,
  appFor,
  appsFor,
  commits,
  expectSuccess,
  holdingProxy,
  ingress,
  keys,
  leaseRequests,
  stack,
  stackSource,
  unique,
  workerSource,
} from "./harness.ts";

// A deploy starts Nodes and waits for every one to serve the new Version.
const DEPLOY_TIMEOUT = 240_000;

const files = (host: string, body: string, stateOptions?: string) => ({
  "alchemy.run.ts": stackSource({ stateOptions, appProps: `hosts: [${JSON.stringify(host)}]` }),
  "worker.ts": workerSource(body),
});

const stateOf = (stage: string) => `_organism/state/OrganismTest/${stage}`;

const refusal = (stage: string) =>
  new RegExp(`stack OrganismTest stage ${stage} is being deployed by \\S+@\\S+ \\(pid \\d+\\)`);

test(
  "deploys from two directories share the state kept in the Organism",
  async () => {
    const host = `${unique("shared")}.test`;
    const laptop = stack(files(host, "from the laptop"));
    const ci = stack(files(host, "from CI"), laptop.stage);
    try {
      expectSuccess("alchemy deploy", await laptop.deploy());
      const app = await appFor(host);
      expect(app).toBeDefined();
      // The deploy presented its Stack lease, so the App names its managers.
      expect(app!.managedBy).toEqual({ stack: "OrganismTest", stage: laptop.stage });
      expect(await keys(`${stateOf(laptop.stage)}/resources`)).not.toBeEmpty();
      expect(existsSync(path.join(laptop.dir, ".alchemy/state"))).toBe(false);

      // Another checkout of the stack updates the same App instead of
      // creating a second one beside it.
      expectSuccess("alchemy deploy from another directory", await ci.deploy());
      expect((await appsFor(host)).map((each) => each.name)).toEqual([app!.name]);
      expect((await appFor(host))?.version).not.toBe(app!.version);
      expect(await ingress(host)).toEqual({ status: 200, body: "from CI" });

      expectSuccess("alchemy destroy", await laptop.destroy());
      expect(await appFor(host)).toBeUndefined();
      // Physical shadows stay in the bucket to fence delayed writes; the
      // State-store contract reports the destroyed stage as absent.
      expect((await api("GET", "/state/stacks")).body).toEqual([]);
      expect((await api("GET", "/state/stacks/OrganismTest/stages")).body).toEqual([]);
      expect(
        (await api("GET", `/state/stacks/OrganismTest/stages/${laptop.stage}/resources`)).body,
      ).toEqual([]);
      expect(
        (await api("GET", `/state/stacks/OrganismTest/stages/${laptop.stage}/output`)).body,
      ).toBeNull();
    } finally {
      await laptop.dispose();
      await ci.dispose();
    }
  },
  DEPLOY_TIMEOUT,
);

test(
  "a concurrent deploy of the same stage is refused, naming the lease holder",
  async () => {
    const host = `${unique("concurrent")}.test`;
    const first = stack(files(host, "first"));
    const second = stack(files(host, "second"), first.stage);
    const proxy = holdingProxy();
    try {
      const running = first.startDeploy(proxy.env);
      await proxy.held;

      const refused = await second.deploy();
      expect(refused.exitCode).not.toBe(0);
      expect(refused.output).toMatch(refusal(first.stage));

      proxy.release();
      expectSuccess("the first alchemy deploy", await running.done);
      expect(await ingress(host)).toEqual({ status: 200, body: "first" });

      // The first deploy released the lease when it finished.
      expectSuccess("the second alchemy deploy, retried", await second.deploy());
      expect(await ingress(host)).toEqual({ status: 200, body: "second" });
    } finally {
      proxy.stop();
      await first.dispose();
    }
  },
  DEPLOY_TIMEOUT,
);

test(
  "a crashed deploy's lease expires and the next deploy goes ahead",
  async () => {
    const host = `${unique("crashed")}.test`;
    const shop = stack(files(host, "hello", "{ ttlSeconds: 10 }"));
    const proxy = holdingProxy();
    try {
      const crashed = shop.startDeploy(proxy.env);
      await proxy.held;
      crashed.kill();
      await crashed.done;
      proxy.stop();

      // Nothing released the lease, so it holds until it runs out.
      const refused = await shop.deploy();
      expect(refused.exitCode).not.toBe(0);
      expect(refused.output).toMatch(refusal(shop.stage));
      const left = Number(/expires in ([\d.]+)s/.exec(refused.output)![1]);
      await Bun.sleep(left * 1000 + 500);

      expectSuccess("alchemy deploy after the lease expired", await shop.deploy());
      expect(await appsFor(host)).toHaveLength(1);
      expect(await ingress(host)).toEqual({ status: 200, body: "hello" });
    } finally {
      proxy.stop();
      await shop.dispose();
    }
  },
  DEPLOY_TIMEOUT,
);

test(
  "a deploy that can't renew its lease stops before another deploy can take it",
  async () => {
    const host = `${unique("unrenewed")}.test`;
    const ttlSeconds = 10;
    const first = stack(files(host, "first", `{ ttlSeconds: ${ttlSeconds} }`));
    const second = stack(files(host, "second"), first.stage);
    // The first deploy's renewals never get an answer, and its Commit is held
    // until it has given up.
    const proxy = holdingProxy({ hold: commits, stall: leaseRequests("PUT") });
    try {
      const running = first.startDeploy(proxy.env);
      await proxy.held;
      const heldAt = performance.now();
      const stopped = await running.done;
      expect(stopped.exitCode).not.toBe(0);
      expect(stopped.output).toContain(
        `lost the Stack lease of stack OrganismTest stage ${first.stage}`,
      );
      // It stopped on its own, before organismd could let the lease go.
      expect(performance.now() - heldAt).toBeLessThan(ttlSeconds * 1000);

      // Its Commit was abandoned, so it never lands over the next deploy's.
      proxy.release();
      expectSuccess("the second alchemy deploy", await second.deploy());
      await Bun.sleep(1000);
      expect(await ingress(host)).toEqual({ status: 200, body: "second" });
    } finally {
      proxy.stop();
      await first.dispose();
    }
  },
  DEPLOY_TIMEOUT,
);

test(
  "a deploy interrupted while its lease is being granted still releases it",
  async () => {
    const host = `${unique("interrupted")}.test`;
    const shop = stack(files(host, "hello"));
    // organismd grants the lease, but the deploy doesn't hear so until after
    // it was interrupted.
    const proxy = holdingProxy({ holdResponse: leaseRequests("POST") });
    try {
      const running = shop.startDeploy(proxy.env);
      await proxy.held;
      running.interrupt();
      await Bun.sleep(1000);
      proxy.release();
      await running.done;

      const lease = `/state/stacks/OrganismTest/stages/${shop.stage}/lease`;
      const taken = await api("POST", lease, { holder: "the test" });
      expect(taken.status).toBe(201);
      expect(
        (await api("DELETE", lease, undefined, { "Organism-Stack-Lease": taken.body.token }))
          .status,
      ).toBe(204);
    } finally {
      proxy.stop();
      await shop.dispose();
    }
  },
  DEPLOY_TIMEOUT,
);

test(
  "a deploy whose event loop stalls past its lease deadline sends nothing more",
  async () => {
    const host = `${unique("stalled")}.test`;
    // Resolving the App's props blocks the event loop for longer than the
    // whole TTL, so neither a renewal nor the watchdog can run meanwhile;
    // the next request must still see that the lease is overdue.
    const shop = stack({
      "alchemy.run.ts": stackSource({
        stateOptions: "{ ttlSeconds: 3 }",
        appProps: `hosts: [${JSON.stringify(host)}],
      placementWeight: worker.workerName.pipe(
        Output.map(() => {
          const until = performance.now() + 4000;
          while (performance.now() < until) {}
          return 1;
        }),
      ),`,
      }),
      "worker.ts": workerSource("hello"),
    });
    try {
      const stalled = await shop.deploy();
      expect(stalled.exitCode).not.toBe(0);
      expect(stalled.output).toContain(
        `lost the Stack lease of stack OrganismTest stage ${shop.stage}`,
      );
      expect(await appFor(host)).toBeUndefined();
    } finally {
      await shop.dispose();
    }
  },
  DEPLOY_TIMEOUT,
);
