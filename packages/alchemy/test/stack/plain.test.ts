// An Organism without Tailscale. The runner runs this file only in its second
// pass, against an organismd with no `tailscale` config; the first pass's
// Organism has Tailscale, so it skips here.
import { afterAll, describe, expect, test } from "bun:test";
import {
  api,
  attributes,
  expectSuccess,
  ingress,
  stack,
  stackSource,
  tailscaleEnabled,
  unique,
  workerSource,
} from "./harness.ts";

// A deploy starts Nodes and waits for every one to serve the new Version.
const DEPLOY_TIMEOUT = 240_000;

describe.skipIf(tailscaleEnabled)("an App on an Organism without Tailscale", () => {
  const host = `${unique("plain")}.test`;
  const shop = stack({
    "alchemy.run.ts": stackSource({ appProps: `hosts: [${JSON.stringify(host)}]` }),
    "worker.ts": workerSource("hello"),
  });
  afterAll(() => shop.dispose(), DEPLOY_TIMEOUT);

  test(
    "keeps its Hosts' URLs and has no service",
    async () => {
      expect((await api("GET", "/status")).body.tailscale.enabled).toBe(false);
      expectSuccess("alchemy deploy", await shop.deploy());
      const attrs = await attributes(shop.stage, "Shop");
      expect(attrs.url).toBe(`http://${host}`);
      expect(attrs.urls).toEqual([`http://${host}`]);
      expect(attrs.tailscale).toBeUndefined();
      expect((await api("GET", `/apps/${attrs.name}`)).body.tailscale).toBeUndefined();
      expect(await ingress(host)).toEqual({ status: 200, body: "hello" });
    },
    DEPLOY_TIMEOUT,
  );

  test(
    "refuses an App without Hosts at plan time",
    async () => {
      const hostless = stack({
        "alchemy.run.ts": stackSource({ appId: "Hostless", appProps: "" }),
        "worker.ts": workerSource("hello"),
      });
      try {
        const run = await hostless.plan();
        expect(run.exitCode).not.toBe(0);
        expect(run.output).toContain(
          "App Hostless: `hosts` must name at least one Host on an Organism without Tailscale",
        );
      } finally {
        await hostless.dispose();
      }
    },
    DEPLOY_TIMEOUT,
  );
});
