import { expect, test } from "bun:test";
import { existsSync } from "node:fs";
import path from "node:path";
import {
  appFor,
  appsFor,
  expectSuccess,
  holdingProxy,
  ingress,
  keys,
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
      expect(await keys(stateOf(laptop.stage))).toBeEmpty();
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
