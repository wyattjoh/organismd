import { expect, test } from "bun:test";
import {
  api,
  appFor,
  appsFor,
  expectSuccess,
  ingress,
  keys,
  lossyProxy,
  stack,
  stackSource,
  unique,
  workerSource,
} from "./harness.ts";

// A deploy starts Nodes and waits for every one to serve the new Version.
const DEPLOY_TIMEOUT = 240_000;

const shopStack = (host: string, body = "hello") =>
  stack({
    "alchemy.run.ts": stackSource({ appProps: `hosts: [${JSON.stringify(host)}]` }),
    "worker.ts": workerSource(body),
  });

test(
  "a retry adopts the App whose create response was lost",
  async () => {
    const host = `${unique("lost")}.test`;
    const shop = shopStack(host);
    const proxy = lossyProxy();
    try {
      const interrupted = await shop.deploy(proxy.env);
      expect(proxy.lost()).toBe(true);
      expect(interrupted.exitCode).not.toBe(0);
      // organismd made the App even though the deploy never heard back.
      const made = await appFor(host);
      expect(made).toBeDefined();

      expectSuccess("retried alchemy deploy", await shop.deploy());
      expect((await appsFor(host)).map((app) => app.name)).toEqual([made!.name]);
      expect((await appFor(host))?.version).not.toBeNull();
      expect(await ingress(host)).toEqual({ status: 200, body: "hello" });

      expectSuccess("alchemy destroy", await shop.destroy());
      expect((await api("GET", `/apps/${made!.name}`)).status).toBe(404);
      expect(await keys(made!.name)).toBeEmpty();
    } finally {
      proxy.stop();
      await shop.dispose();
    }
  },
  DEPLOY_TIMEOUT,
);

test(
  "destroy removes an App whose create was interrupted",
  async () => {
    const host = `${unique("orphan")}.test`;
    const shop = shopStack(host);
    const proxy = lossyProxy();
    try {
      expect((await shop.deploy(proxy.env)).exitCode).not.toBe(0);
      const made = await appFor(host);
      expect(made).toBeDefined();

      expectSuccess("alchemy destroy", await shop.destroy());
      expect((await api("GET", `/apps/${made!.name}`)).status).toBe(404);
      expect(await keys(made!.name)).toBeEmpty();
    } finally {
      proxy.stop();
      await shop.dispose();
    }
  },
  DEPLOY_TIMEOUT,
);
