// Deploys with a deploy API token (ADR 0016): it deploys and destroys its
// own stack's stage, and a deploy of a stage outside its Scope stops at once
// with organismd's reason.
import { afterAll, describe, expect, test } from "bun:test";
import {
  DEPLOY_TIMEOUT,
  api,
  appFor,
  expectSuccess,
  serve,
  stack,
  stackSource,
  workerSource,
} from "./harness.ts";

/**
 * Mints a deploy token, with the run's admin token, for `stages` of the
 * stacks' shared stack name.
 */
const mintDeploy = async (stages: string[], allow: string[]) => {
  const { status, body } = await api("POST", "/api-tokens", {
    name: "stack-test",
    role: "deploy",
    scope: { stack: "OrganismTest", stages, allow },
  });
  expect(status).toBe(201);
  return body as { id: string; token: string };
};

describe("a deploy token", () => {
  const shop = stack({
    "alchemy.run.ts": stackSource({}),
    "worker.ts": workerSource("scoped"),
  });
  const other = stack({
    "alchemy.run.ts": stackSource({}),
    "worker.ts": workerSource("other"),
  });
  const minted: string[] = [];
  afterAll(async () => {
    await Promise.all([shop.dispose(), other.dispose()]);
    await Promise.all(minted.map((id) => api("DELETE", `/api-tokens/${id}`)));
  }, DEPLOY_TIMEOUT);

  test(
    "deploys and destroys its own stage, and is refused another",
    async () => {
      const scoped = await mintDeploy([shop.stage], ["create", "delete"]);
      minted.push(scoped.id);
      const env = { ORGANISM_API_TOKEN: scoped.token };

      expectSuccess("alchemy deploy", await shop.deploy(env));
      const app = (await appFor(shop.stage))!;
      expect(app.managedBy).toEqual({ stack: "OrganismTest", stage: shop.stage });
      expect(await serve(shop.stage)).toEqual({ status: 200, body: "scoped" });

      const refused = await other.deploy(env);
      expect(refused.exitCode).not.toBe(0);
      expect(refused.output).toContain(`stack OrganismTest stage ${other.stage} is outside`);
      expect(
        (await api("GET", "/status")).body.apps.map((app: any) => app.managedBy?.stage),
      ).not.toContain(other.stage);

      expectSuccess("alchemy destroy", await shop.destroy(env));
      expect((await api("GET", `/apps/${app.name}`)).status).toBe(404);
    },
    DEPLOY_TIMEOUT,
  );

  test(
    "creates no App without the create capability",
    async () => {
      const plain = await mintDeploy([other.stage], []);
      minted.push(plain.id);
      const refused = await other.deploy({ ORGANISM_API_TOKEN: plain.token });
      expect(refused.exitCode).not.toBe(0);
      expect(refused.output).toContain("does not allow `create`");
    },
    DEPLOY_TIMEOUT,
  );
});
