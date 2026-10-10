import { describe, expect, test } from "bun:test";
import { mkdtempSync, writeFileSync } from "node:fs";
import { tmpdir } from "node:os";
import path from "node:path";
import { ROUTER_MODULE, ROUTES_VAR, routerArtifact } from "../../src/router.ts";

type Handler = { fetch: (request: Request, env: Record<string, unknown>) => Promise<Response> };

/**
 * The router's module, loaded as celld would load it.
 */
const loadRouter = async () => {
  const file = path.join(mkdtempSync(path.join(tmpdir(), "organism-router-")), "router.mjs");
  writeFileSync(file, ROUTER_MODULE);
  return ((await import(file)) as { default: Handler }).default;
};

/**
 * A binding answering with `name` and the path it was asked for.
 */
const binding = (name: string) => ({
  fetch: async (request: Request) => new Response(`${name} ${new URL(request.url).pathname}`),
});

describe("an App's router", () => {
  const { artifact } = routerArtifact({
    primary: "api",
    workerServices: { greeter: "greeter", admin: "api" },
  });
  const config = artifact.config as {
    services: { binding: string; service: string }[];
    vars: Record<string, string>;
  };
  const env: Record<string, unknown> = {
    ...config.vars,
    ...Object.fromEntries(
      config.services.map((service) => [service.binding, binding(service.service)]),
    ),
  };

  test("binds each Worker it routes to once", () => {
    expect(config.services).toEqual([
      { binding: "__ORGANISM_WORKER_0", service: "api" },
      { binding: "__ORGANISM_WORKER_1", service: "greeter" },
    ]);
    expect(JSON.parse(config.vars[ROUTES_VAR]!)).toEqual({
      primary: "__ORGANISM_WORKER_0",
      services: { greeter: "__ORGANISM_WORKER_1", admin: "__ORGANISM_WORKER_0" },
    });
  });

  test("sends a Worker Service's Host to its Worker, and anything else to the Primary Worker", async () => {
    const router = await loadRouter();
    const answer = async (host: string, path = "/") => {
      const request = new Request(`http://${host}${path}`, { headers: { Host: host } });
      return (await router.fetch(request, env)).text();
    };
    // Serve proxies over plain HTTP and keeps the client's Host.
    expect(await answer("greeter.tailnet.ts.net", "/hi")).toBe("greeter /hi");
    expect(await answer("GREETER.tailnet.ts.net:443")).toBe("greeter /");
    expect(await answer("greeter:8080")).toBe("greeter /");
    expect(await answer("admin.tailnet.ts.net")).toBe("api /");
    expect(await answer("shop.tailnet.ts.net")).toBe("api /");
    expect(await answer("127.0.0.1:20000")).toBe("api /");
    // A name no Worker Service has, even one every object has.
    expect(await answer("constructor.tailnet.ts.net")).toBe("api /");
  });

  test("changes its digest only with its routes", () => {
    const routes = { primary: "api", workerServices: { greeter: "greeter" } };
    expect(routerArtifact(routes).digest).toBe(routerArtifact({ ...routes }).digest);
    expect(routerArtifact(routes).digest).not.toBe(
      routerArtifact({ ...routes, workerServices: { hello: "greeter" } }).digest,
    );
  });
});
