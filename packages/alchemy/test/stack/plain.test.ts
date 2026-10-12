// An Organism without Tailscale. The runner runs this file only in its second
// pass, against an organismd with no `tailscale` config; the first pass's
// Organism has Tailscale, so it skips here.
import { afterAll, describe, expect, test } from "bun:test";
import {
  DEPLOY_TIMEOUT,
  api,
  attributes,
  expectSuccess,
  stack,
  stackSource,
  tailscaleEnabled,
  workerSource,
} from "./harness.ts";

describe.skipIf(tailscaleEnabled)("an App on an Organism without Tailscale", () => {
  const shop = stack({
    "alchemy.run.ts": stackSource({}),
    "worker.ts": workerSource("hello"),
  });
  afterAll(() => shop.dispose(), DEPLOY_TIMEOUT);

  test(
    "is reached on its Node's port and has no service",
    async () => {
      expect((await api("GET", "/status")).body.tailscale.enabled).toBe(false);
      expectSuccess("alchemy deploy", await shop.deploy());
      const attrs = await attributes(shop.stage, "Api");
      const view = (await api("GET", `/apps/${attrs.organism.app}`)).body;
      expect(attrs.organism.port).toBe(view.port);
      expect(attrs.url).toBe(`http://127.0.0.1:${view.port}`);
      expect(attrs.urls).toEqual([attrs.url]);
      expect(attrs.organism.service?.url).toBeUndefined();
      expect(view.workers.map((worker: any) => worker.service?.url)).toEqual([undefined]);
      const response = await fetch(attrs.url);
      expect({ status: response.status, body: await response.text() }).toEqual({
        status: 200,
        body: "hello",
      });
    },
    DEPLOY_TIMEOUT,
  );
});
