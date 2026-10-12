import { describe, expect, test } from "bun:test";
import { mkdtempSync, writeFileSync } from "node:fs";
import { tmpdir } from "node:os";
import path from "node:path";
import { ROUTER_MODULE, ROUTES_VAR, routerArtifact } from "../../src/router.ts";

type Controller = { cron: string; scheduledTime: number; noRetry: () => void };
type Handler = {
  fetch: (request: Request, env: Record<string, unknown>) => Promise<Response>;
  scheduled: (controller: Controller, env: Record<string, unknown>) => Promise<void>;
};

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
    defaultScript: "api",
    services: { greeter: "greeter", admin: "api" },
  });
  const config = artifact.config as {
    services: { binding: string; service: string }[];
    vars: Record<string, string>;
  };
  const routed = config;
  /**
   * The router's env: its vars, and each binding answering as its Worker.
   */
  const envOf = (config: typeof routed): Record<string, unknown> => ({
    ...config.vars,
    ...Object.fromEntries(
      config.services.map((service) => [service.binding, binding(service.service)]),
    ),
  });
  const env = envOf(config);

  test("binds each Worker it routes to once", () => {
    expect(config.services).toEqual([
      { binding: "__ORGANISM_WORKER_0", service: "api" },
      { binding: "__ORGANISM_WORKER_1", service: "greeter" },
    ]);
    expect(JSON.parse(config.vars[ROUTES_VAR]!)).toEqual({
      defaultScript: "__ORGANISM_WORKER_0",
      services: { greeter: "__ORGANISM_WORKER_1", admin: "__ORGANISM_WORKER_0" },
    });
  });

  test("sends a Worker Service's Host to its Worker, and anything else to the default script", async () => {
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

  test("sends a public hostname to its Worker before reading the Host's first label", async () => {
    const { artifact } = routerArtifact({
      defaultScript: "api",
      services: { greeter: "greeter" },
      hostnames: { "shop.example.test": "greeter", "greeter.example.test": "api" },
    });
    const config = artifact.config as typeof routed;
    const router = await loadRouter();
    const answer = async (host: string) => {
      const request = new Request(`http://${host}/`, { headers: { Host: host } });
      return (await router.fetch(request, envOf(config))).text();
    };
    // Pingap forwards the public Host unchanged.
    expect(await answer("shop.example.test")).toBe("greeter /");
    expect(await answer("SHOP.example.test.:443")).toBe("greeter /");
    // The full hostname wins over a first label naming another Worker.
    expect(await answer("greeter.example.test")).toBe("api /");
    expect(await answer("greeter.tailnet.ts.net")).toBe("greeter /");
    expect(await answer("other.example.test")).toBe("api /");
  });

  test("changes its digest only with its routes", () => {
    const routes = { defaultScript: "api", services: { greeter: "greeter" } };
    expect(routerArtifact(routes).digest).toBe(routerArtifact({ ...routes }).digest);
    expect(routerArtifact(routes).digest).not.toBe(
      routerArtifact({ ...routes, services: { hello: "greeter" } }).digest,
    );
  });
});

describe("an App's router firing its Workers' crons", () => {
  const routes = {
    defaultScript: "api",
    services: {},
    crons: { api: ["0 * * * *", "* * * * *"], greeter: ["* * * * *"], quiet: [] },
  };
  const { artifact } = routerArtifact(routes);
  const config = artifact.config as {
    services: { binding: string; service: string; entrypoint?: string }[];
    vars: Record<string, string>;
    triggers?: { crons: string[] };
  };

  test("declares the union of its Workers' crons and binds each one's scheduled entrypoint", () => {
    expect(config.triggers).toEqual({ crons: ["* * * * *", "0 * * * *"] });
    expect(config.services).toEqual([
      { binding: "__ORGANISM_WORKER_0", service: "api" },
      { binding: "__ORGANISM_SCHEDULED_0", service: "api", entrypoint: "__OrganismScheduled" },
      { binding: "__ORGANISM_SCHEDULED_1", service: "greeter", entrypoint: "__OrganismScheduled" },
    ]);
    // Without crons, it declares none and binds no scheduled entrypoint.
    const plain = routerArtifact({ defaultScript: "api", services: {}, crons: { api: [] } });
    expect(plain.artifact.config.triggers).toBeUndefined();
    expect(plain.artifact.config.services).toEqual([
      { binding: "__ORGANISM_WORKER_0", service: "api" },
    ]);
    expect(plain.digest).toBe(routerArtifact({ defaultScript: "api", services: {} }).digest);
  });

  /**
   * The router's env, with each scheduled entrypoint answering through
   * `answer` for its Worker, recording each call in `calls`.
   */
  const envWith = (
    calls: string[],
    answer: (script: string) => { error?: string; noRetry: boolean } = () => ({ noRetry: false }),
  ) => ({
    ...config.vars,
    ...Object.fromEntries(
      config.services.map((service) => [
        service.binding,
        {
          run: async (event: { cron: string; scheduledTime: number }) => {
            calls.push(`${service.service} ${event.cron} ${event.scheduledTime}`);
            return answer(service.service);
          },
        },
      ]),
    ),
  });
  const controller = (cron: string, scheduledTime: number) => {
    const state = { noRetry: false };
    return { state, controller: { cron, scheduledTime, noRetry: () => (state.noRetry = true) } };
  };

  test("runs a cron on every Worker declaring it, two Workers with one expression both", async () => {
    const router = await loadRouter();
    const calls: string[] = [];
    await router.scheduled(controller("* * * * *", 60_000).controller, envWith(calls));
    expect(calls.sort()).toEqual(["api * * * * * 60000", "greeter * * * * * 60000"]);
    calls.length = 0;
    await router.scheduled(controller("0 * * * *", 3_600_000).controller, envWith(calls));
    expect(calls).toEqual(["api 0 * * * * 3600000"]);
  });

  test("fails a run a Worker failed, and its retry runs only the Workers still owed", async () => {
    const router = await loadRouter();
    const calls: string[] = [];
    let failing = true;
    const env = envWith(calls, (script) =>
      script === "greeter" && failing ? { error: "boom", noRetry: false } : { noRetry: false },
    );
    const first = controller("* * * * *", 120_000);
    await expect(router.scheduled(first.controller, env)).rejects.toThrow(
      'cron "* * * * *" failed on Worker greeter: boom',
    );
    expect(first.state.noRetry).toBe(false);
    failing = false;
    calls.length = 0;
    await router.scheduled(controller("* * * * *", 120_000).controller, env);
    expect(calls).toEqual(["greeter * * * * * 120000"]);
    // The occurrence is settled, so a later one runs on both again.
    calls.length = 0;
    await router.scheduled(controller("* * * * *", 180_000).controller, env);
    expect(calls.sort()).toEqual(["api * * * * * 180000", "greeter * * * * * 180000"]);
  });

  test("passes a Worker's noRetry on when no failing Worker wants a retry", async () => {
    const router = await loadRouter();
    const calls: string[] = [];
    const env = envWith(calls, (script) =>
      script === "greeter" ? { error: "boom", noRetry: true } : { noRetry: false },
    );
    const run = controller("* * * * *", 240_000);
    await expect(router.scheduled(run.controller, env)).rejects.toThrow("boom");
    expect(run.state.noRetry).toBe(true);
  });
});
