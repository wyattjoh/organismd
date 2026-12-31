import { afterAll, expect, test } from "bun:test";
import { createHash } from "node:crypto";
import { accessMarker } from "../../src/commit.ts";
import { compileWorkerAccess } from "../../src/worker-access.ts";
import {
  api,
  appFor,
  DEPLOY_TIMEOUT,
  expectKnownFailure,
  expectSuccess,
  nodeAddress,
  pingapRoutes,
  pollUntil,
  stack,
  stackSource,
  unique,
  websocketExchange,
} from "./harness.ts";

// Worker Access needs the Landlock sandbox (ADR 0011). Without it the daemon
// refuses a gated Commit, so these cases skip, printing SKIPPED, unless
// `ORGANISM_REQUIRE_SANDBOX` is exactly `1`, which makes them run and fail.
const sandboxMode = (await api("GET", "/status")).body.sandbox?.mode;
const skipAccess = sandboxMode !== "landlock" && process.env.ORGANISM_REQUIRE_SANDBOX !== "1";
if (skipAccess) {
  console.log(
    `SKIPPED worker-access.test.ts: the Organism's sandbox mode is ${sandboxMode ?? "unknown"}, not landlock`,
  );
}

const source = {
  name: "worker.js",
  content: `import { DurableObject } from "cloudflare:workers";
  function echo() {
    const [client, server] = Object.values(new WebSocketPair());
    server.accept();
    server.addEventListener("message", (event) => server.send(event.data));
    server.addEventListener("close", (event) => server.close(event.code, event.reason));
    return new Response(null, { status: 101, webSocket: client });
  }
  export class Counter extends DurableObject {
    async fetch(request) {
      const count = ((await this.ctx.storage.get("count")) ?? 0) + 1;
      await this.ctx.storage.put("count", count);
      return request.headers.get("Upgrade") === "websocket" ? echo() : new Response(String(count));
    }
  }
  export default { async fetch(request, env) {
    const path = new URL(request.url).pathname;
    if (path === "/count" || path === "/socket") {
      return env.COUNTER.get(env.COUNTER.idFromName("one")).fetch(request);
    }
    if (path === "/worker-socket") return echo();
    return Response.json({
      login: request.headers.get("Cf-Access-Authenticated-User-Email"),
      jwt: request.headers.get("Cf-Access-Jwt-Assertion"),
      body: request.method === "POST" ? await request.text() : null,
    });
  } };`,
};
const publicHost = `${unique("access")}.example.test`;
const fixture = stack({
  "alchemy.run.ts": stackSource({
    workerProps: `domain: ${JSON.stringify(publicHost)}, env: { COUNTER: Cloudflare.DurableObject("Counter") },`,
  }),
  "worker.ts": source.content,
});
const login = { "Tailscale-User-Login": "Sam@EXAMPLE.com" };
const machine = (app: string, worker: string) => ({
  "Tailscale-App-Capabilities": JSON.stringify({
    "organism.dev/cap/access": [{ v: 1, app, worker, service: "ci" }],
  }),
});
const scopedPolicy = () => {
  const policy = compileWorkerAccess("Api", {
    policies: [
      {
        decision: "allow",
        include: [
          { email: { email: "Sam@example.com" } },
          { serviceToken: { tokenId: "cap-service:ci" } },
        ],
      },
    ],
  });
  if (!policy) throw new Error("expected a policy");
  return accessMarker({
    policy,
    digest: createHash("sha256").update(JSON.stringify(policy)).digest("hex"),
  });
};
afterAll(() => fixture.dispose(), DEPLOY_TIMEOUT);

const accessSource = (email: string) =>
  stackSource({
    preamble: `
    const team = yield* Cloudflare.Access.Group("Team", { include: [{ email: { email: ${JSON.stringify(email)} } }] });
    const policy = yield* Cloudflare.Access.Policy("TeamOnly", { decision: "allow", include: [{ group: { id: team.groupId } }] });
  `,
    workerProps:
      'access: { policies: [policy.policyId] }, env: { COUNTER: Cloudflare.DurableObject("Counter") },',
  });
const stock = stack({
  "alchemy.run.ts": accessSource("Sam@example.com"),
  "worker.ts": source.content,
});
afterAll(() => stock.dispose(), DEPLOY_TIMEOUT);

test.skipIf(skipAccess)(
  "deploys stock Access and reconciles group-only edits and gate removal",
  async () => {
    expectSuccess("deploy Worker with stock Access", await stock.deploy());
    const { name } = (await appFor(stock.stage))!;
    const accessView = async () => {
      const { status, body } = await api("GET", "/status");
      expect(status).toBe(200);
      const app = (
        body.apps as { name: string; workers: { role: string; access?: unknown }[] }[]
      ).find((app) => app.name === name)!;
      expect(app.workers.map((worker) => worker.role)).toEqual(["primary"]);
      return app.workers[0]?.access;
    };
    const reach = async (headers?: Record<string, string>) =>
      fetch(`http://${await nodeAddress(name)}/`, { headers, signal: AbortSignal.timeout(5000) });
    const other = { "Tailscale-User-Login": "Kim@example.com" };
    expect((await reach()).status).toBe(403);
    expect((await reach(login)).status).toBe(200);
    expect((await reach(other)).status).toBe(403);
    const original = await accessView();
    expect(original).toEqual({
      mode: "tailnet",
      policyCount: 1,
      digest: expect.stringMatching(/^[a-f0-9]{64}$/),
    });
    stock.write("alchemy.run.ts", accessSource("Kim@example.com"));
    expectSuccess("deploy changed Group", await stock.deploy());
    expect((await reach(login)).status).toBe(403);
    expect((await reach(other)).status).toBe(200);
    const updated = await accessView();
    expect(updated).toEqual({
      mode: "tailnet",
      policyCount: 1,
      digest: expect.stringMatching(/^[a-f0-9]{64}$/),
    });
    expect(updated).not.toEqual(original);
    stock.write(
      "alchemy.run.ts",
      stackSource({ workerProps: 'env: { COUNTER: Cloudflare.DurableObject("Counter") },' }),
    );
    expectSuccess("remove access and local declarations", await stock.deploy());
    expect((await reach()).status).toBe(200);
    expect(await accessView()).toBeUndefined();
  },
  DEPLOY_TIMEOUT,
);

test.skipIf(skipAccess)(
  "preserves a gated Worker-owned WebSocket upgrade through the router",
  async () => {
    const reproduction = stack({
      "alchemy.run.ts": accessSource("Sam@example.com"),
      "worker.ts": source.content,
    });
    try {
      expectSuccess("deploy gated Worker", await reproduction.deploy());
      const { name } = (await appFor(reproduction.stage))!;
      expect(
        await websocketExchange(name, "/worker-socket", ["routed Worker echo"], login),
      ).toEqual(["routed Worker echo"]);
    } finally {
      await reproduction.dispose();
    }
  },
  DEPLOY_TIMEOUT,
);

const assets = stack({
  "alchemy.run.ts": stackSource({
    preamble:
      'const files = yield* Cloudflare.Worker("Files", { assets: { directory: "./files" } });',
    workerProps: 'assets: { directory: "./public" }, env: { FILES: files },',
  }),
  "worker.ts": `export default { fetch(request, env) {
    if (new URL(request.url).pathname === "/internal") return env.FILES.fetch("http://internal/file.txt");
    return new Response("worker fallback");
  } };`,
  "public/main.txt": "visible assets",
  "files/file.txt": "only assets",
});
afterAll(() => assets.dispose(), DEPLOY_TIMEOUT);

test.skipIf(skipAccess)(
  "adds and removes a singleton's gate and preserves it when a Commit is refused",
  async () => {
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
    const { artifact, script } = initial.workers[0] as { artifact: string; script: string };
    expect(roles(initial)).toEqual(["primary"]);
    const reach = async (init?: RequestInit, route = "/") =>
      fetch(`http://${await nodeAddress(name)}${route}`, {
        ...init,
        signal: AbortSignal.timeout(5_000),
      });
    expect((await reach()).status).toBe(200);

    expect(await websocketExchange(name, "/worker-socket", ["direct Worker echo"])).toEqual([
      "direct Worker echo",
    ]);
    const access = scopedPolicy();
    const worker = { artifact, script, service: {}, public: { hostnames: [publicHost] } };
    const commit = (workers: unknown[], defaultScript = script) =>
      api("POST", `${path}/commit`, { defaultScript, workers });
    const added = await commit([{ ...worker, access }]);
    expect(added.status, JSON.stringify(added.body)).toBe(200);
    const gated = await topology();
    expect(roles(gated)).toEqual(["primary"]);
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
      headers: { ...login, "Cf-Access-Jwt-Assertion": "spoof" },
    });
    expect(accepted.status).toBe(200);
    expect(await accepted.json()).toEqual({
      login: "Sam@EXAMPLE.com",
      jwt: null,
      body: "unchanged",
    });

    const gatedAddress = await nodeAddress(name);
    await pollUntil(
      async () => pingapRoutes()[publicHost],
      (route) => route === gatedAddress,
      { timeoutMs: 10_000, intervalMs: 100 },
    );
    expect(
      (
        await reach({
          headers: {
            host: publicHost,
            "Tailscale-User-Login": "",
            "Tailscale-App-Capabilities": "",
            "Cf-Access-Jwt-Assertion": "spoof",
            "Cf-Access-Authenticated-User-Email": "spoof@example.com",
          },
        })
      ).status,
    ).toBe(403);
    expect((await reach({ headers: machine(name, "other-worker") }, "/count")).status).toBe(403);
    expect((await reach({ headers: machine("other-app", name) }, "/count")).status).toBe(403);
    expect(
      (
        await reach(
          {
            headers: {
              ...machine(name, name),
              "Tailscale-User-Login": "=?UTF-8?Q?Sam?=@example.com",
            },
          },
          "/count",
        )
      ).status,
    ).toBe(403);
    await expect(websocketExchange(name, "/socket", ["denied"])).rejects.toThrow(
      "expected 101, got 403",
    );
    await expect(websocketExchange(name, "/worker-socket", ["denied"])).rejects.toThrow(
      "expected 101, got 403",
    );
    expect(await (await reach({ headers: machine(name, name) }, "/count")).text()).toBe("1");
    expect(await websocketExchange(name, "/socket", ["first", "second"], login)).toEqual([
      "first",
      "second",
    ]);
    expect(await (await reach({ headers: login }, "/count")).text()).toBe("3");

    const failedRemoval = await commit([worker], "missing-worker");
    expect(failedRemoval.status, JSON.stringify(failedRemoval.body)).toBe(400);
    expect(failedRemoval.body.error).toContain("defaultScript");
    const stillGated = await topology();
    expect(roles(stillGated)).toEqual(["primary"]);
    expect(stillGated.version).toBe(gated.version);
    expect((await reach()).status).toBe(403);

    const removed = await commit([worker]);
    expect(removed.status, JSON.stringify(removed.body)).toBe(200);
    const open = await topology();
    expect(roles(open)).toEqual(["primary"]);
    expect(open.version).toBe(initial.version);
    expect((await reach()).status).toBe(200);
  },
  DEPLOY_TIMEOUT,
);

test.skipIf(skipAccess)(
  "authenticates before routed Worker assets and asset-only members",
  async () => {
    expectSuccess("deploy the routed asset stack", await assets.deploy());
    const { name } = (await appFor(assets.stage))!;
    const path = `/apps/${name}`;
    const topology = await api("GET", `${path}/workers`);
    expect(topology.status, JSON.stringify(topology.body)).toBe(200);
    const workers = topology.body.workers as { role: string; script: string; artifact: string }[];
    expect(workers.map(({ role }) => role).sort()).toEqual(["member", "primary"]);
    const files = workers.find((worker) => worker.role === "member")!.script;
    const access = scopedPolicy();
    const gated = await api("POST", `${path}/commit`, {
      defaultScript: workers.find((worker) => worker.role === "primary")!.script,
      workers: workers.map(({ artifact, script }) => ({
        artifact,
        script,
        access,
        service: {},
        public: null,
      })),
    });
    expect(gated.status, JSON.stringify(gated.body)).toBe(200);
    const address = await nodeAddress(name);
    const request = (
      path: string,
      host: string,
      headers: Record<string, string> = {},
      method = "GET",
    ) =>
      fetch(`http://${address}${path}`, {
        headers: { host, ...headers },
        method,
        signal: AbortSignal.timeout(5000),
      });
    for (const [route, host, body] of [
      ["/main.txt", "elsewhere", "visible assets"],
      ["/file.txt", files, "only assets"],
    ] as const) {
      expect((await request(route, host)).status).toBe(403);
      expect((await request(route, host, {}, "HEAD")).status).toBe(403);
      const allowed = await request(route, host, login);
      expect(allowed.status).toBe(200);
      expect(await allowed.text()).toBe(body);
      const etag = allowed.headers.get("etag");
      expect(etag).not.toBeNull();
      expect((await request(route, host, { "If-None-Match": etag! })).status).toBe(403);
      expect((await request(route, host, { ...login, "If-None-Match": etag! })).status).toBe(304);
      expect((await request(route, host, { Range: "bytes=0-2" })).status).toBe(403);
      const range = await request(route, host, { ...login, Range: "bytes=0-2" });
      // Known limitation (INFRA-482): the pinned stock workerd serves Assets
      // Range requests as 200 with the full body. Pin that, and keep the real
      // 206 assertion live so it fails loudly once stock workerd honors Range.
      const rangeBody = await range.text();
      expect(range.status).toBe(200);
      expect(rangeBody).toBe(body);
      await expectKnownFailure("INFRA-482", () => {
        expect(range.status).toBe(206);
        expect(rangeBody).toBe(body.slice(0, 3));
      });
      const head = await request(route, host, login, "HEAD");
      expect(head.status).toBe(200);
      expect(await head.text()).toBe("");
    }
    expect((await request("/file.txt", files, machine(name, name))).status).toBe(403);
    expect((await request("/file.txt", files, machine(name, files))).status).toBe(200);
    expect((await request("/missing", files)).status).toBe(403);
    expect((await request("/missing", files, login)).status).toBe(404);
    expect(await (await request("/missing", name, login)).text()).toBe("worker fallback");
    expect(await (await request("/internal", name, login)).text()).toBe("only assets");
  },
  DEPLOY_TIMEOUT,
);
