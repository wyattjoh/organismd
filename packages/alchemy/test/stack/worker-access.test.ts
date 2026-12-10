import { afterAll, expect, test } from "bun:test";
import { createHash } from "node:crypto";
import type { Artifact } from "../../src/client.ts";
import { accessMarker } from "../../src/commit.ts";
import { routerArtifact } from "../../src/router.ts";
import { compileWorkerAccess } from "../../src/worker-access.ts";
import {
  api,
  appFor,
  DEPLOY_TIMEOUT,
  expectSuccess,
  nodeAddress,
  stack,
  stackSource,
} from "./harness.ts";

const source = {
  name: "worker.js",
  content: `export default { async fetch(request) {
    return Response.json({
      login: request.headers.get("Cf-Access-Authenticated-User-Email"),
      jwt: request.headers.get("Cf-Access-Jwt-Assertion"),
      body: request.method === "POST" ? await request.text() : null,
    });
  } };`,
};
const fixture = stack({ "alchemy.run.ts": stackSource({}), "worker.ts": source.content });
afterAll(() => fixture.dispose(), DEPLOY_TIMEOUT);

const stage = async (artifact: Artifact): Promise<string> => {
  const { status, body } = await api("POST", "/artifacts", artifact);
  expect(status, JSON.stringify(body)).toBe(201);
  return body.id;
};

test(
  "adds and removes the router on an existing singleton, and restores the gate on rollback",
  async () => {
    // Keep the Alchemy refusal until ticket 6. Deploy the stock singleton,
    // then use the same versioned Commit wire contract as its provider.
    expectSuccess("deploy the original singleton", await fixture.deploy());
    const { name } = (await appFor(fixture.stage))!;
    const path = `/apps/${name}`;
    const topology = async () => {
      const { status, body } = await api("GET", `${path}/workers`);
      expect(status, JSON.stringify(body)).toBe(200);
      return body;
    };
    const roles = (view: { workers: { role: string }[] }) => view.workers.map((row) => row.role);
    const initial = await topology();
    const artifact = initial.workers[0].artifact as string;
    expect(roles(initial)).toEqual(["anchor"]);
    const address = await nodeAddress(name);
    const reach = async (init?: RequestInit) =>
      fetch(`http://${address}/`, {
        ...init,
        signal: AbortSignal.timeout(5_000),
      });
    expect((await reach()).status).toBe(200);

    const policy = compileWorkerAccess(name, {
      policies: [{ decision: "allow", include: ["everyone"] }],
    });
    if (!policy) throw new Error("expected a policy");
    const access = accessMarker({
      policy,
      digest: createHash("sha256").update(JSON.stringify(policy)).digest("hex"),
    });
    const router = await stage(
      routerArtifact({
        defaultScript: name,
        services: { [name]: name },
        access: { app: name, policies: { [name]: policy } },
      }).artifact,
    );
    const worker = { artifact, script: name, service: {}, public: null };
    const commit = (workers: unknown[]) =>
      api("POST", `${path}/commit`, { defaultScript: name, workers });
    const added = await commit([
      { ...worker, access },
      { artifact: router, router: true },
    ]);
    expect(added.status, JSON.stringify(added.body)).toBe(200);
    const gated = await topology();
    expect(roles(gated)).toEqual(["anchor", "router"]);
    expect(gated.version).not.toBe(initial.version);
    const refused = await reach({
      headers: { "Cf-Access-Authenticated-User-Email": "spoof@example.com" },
    });
    expect(refused.status).toBe(403);
    expect(refused.headers.get("Cache-Control")).toBe("no-store");
    // Synthetic trusted ingress, not evidence of live Serve authentication.
    const accepted = await reach({
      method: "POST",
      body: "unchanged",
      headers: { "Tailscale-User-Login": "Sam@EXAMPLE.com", "Cf-Access-Jwt-Assertion": "spoof" },
    });
    expect(accepted.status).toBe(200);
    expect(await accepted.json()).toEqual({
      login: "Sam@EXAMPLE.com",
      jwt: null,
      body: "unchanged",
    });

    const broken = await stage({
      module: source,
      wasm: [],
      config: {
        compatibility_date: "2026-09-01",
        d1_databases: [{ binding: "DB", database_name: "access-rollback" }],
      },
      d1Migrations: [{ name: "migrations/0001_bad.sql", content: "NOT VALID SQL;" }],
    });
    const failedRemoval = await commit([{ ...worker, artifact: broken }]);
    expect(failedRemoval.status, JSON.stringify(failedRemoval.body)).toBe(500);
    expect(failedRemoval.body.error).toContain("rolled back");
    const rolledBack = await topology();
    expect(roles(rolledBack)).toEqual(["anchor", "router"]);
    expect(rolledBack.version).toBe(gated.version);
    expect((await reach()).status).toBe(403);

    const removed = await commit([worker]);
    expect(removed.status, JSON.stringify(removed.body)).toBe(200);
    const open = await topology();
    expect(roles(open)).toEqual(["anchor"]);
    expect(open.version).toBe(initial.version);
    expect((await reach()).status).toBe(200);
  },
  DEPLOY_TIMEOUT,
);
