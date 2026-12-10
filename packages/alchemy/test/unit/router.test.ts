import { describe, expect, test } from "bun:test";
import { ACCESS_VAR, ROUTER_MODULE, ROUTES_VAR, routerArtifact } from "../../src/router.ts";
import { compileWorkerAccess } from "../../src/worker-access.ts";

type Controller = { cron: string; scheduledTime: number; noRetry: () => void };
type Handler = {
  fetch: (request: Request, env: Record<string, unknown>) => Promise<Response>;
  scheduled: (controller: Controller, env: Record<string, unknown>) => Promise<void>;
};

/**
 * The router's module, loaded as celld would load it.
 */
let moduleId = 0;
const loadRouter = async (content = ROUTER_MODULE) => {
  const url = `data:text/javascript;base64,${Buffer.from(`// isolate ${moduleId++}\n${content}`).toString("base64")}`;
  return ((await import(url)) as { default: Handler }).default;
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

  test.each([false, true])(
    "passes through a Worker's redirect (spoofed Access header: %s)",
    async (spoofed) => {
      const router = await loadRouter();
      const redirect = new Response(null, {
        status: 302,
        headers: {
          Location: "https://id.example.test/sign-in",
          "Set-Cookie": "state=opaque; Path=/; Secure; HttpOnly",
        },
      });
      const request = new Request("https://shop.example.test/sign-in", { redirect: "follow" });
      if (spoofed) request.headers.set("Cf-Access-Jwt-Assertion", "untrusted");
      const response = await router.fetch(request, {
        ...env,
        __ORGANISM_WORKER_0: {
          fetch: (forwarded: Request) => {
            expect(forwarded.redirect).toBe("manual");
            expect(forwarded.headers.has("Cf-Access-Jwt-Assertion")).toBe(false);
            return redirect;
          },
        },
      });
      expect(response).toBe(redirect);
      expect(response.status).toBe(302);
      expect(response.headers.get("Location")).toBe("https://id.example.test/sign-in");
      expect(response.headers.get("Set-Cookie")).toBe("state=opaque; Path=/; Secure; HttpOnly");
    },
  );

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

const user = (login: string) => ({ "Tailscale-User-Login": login });
const grant = (scope: object, worker = "api", app = "shop") => ({ v: 1, app, worker, ...scope });
const capHeader = (records: unknown[]) => ({
  "Tailscale-App-Capabilities": JSON.stringify({ "organism.dev/cap/access": records }),
});
const gate = (policies: unknown[]) => {
  const compiled = compileWorkerAccess("Api", { policies });
  if (!compiled) throw new Error("expected compiled Worker Access");
  return compiled;
};

const gatedRouter = async () => {
  const policy = gate([
    {
      decision: "allow",
      include: [{ group: "cap-group:finance" }],
      require: [{ emailDomain: "example.com" }],
      exclude: [{ email: "blocked@example.com" }],
    },
    { decision: "allow", include: [{ serviceToken: "cap-service:ci" }] },
  ]);
  const { artifact } = routerArtifact({
    defaultScript: "api",
    services: { api: "api", open: "open", public: "open" },
    hostnames: { "public.example.test": "api" },
    crons: { api: ["* * * * *"] },
    access: { app: "shop", policies: { api: policy, open: null } },
  });
  const config = artifact.config as { vars: Record<string, string> };
  const received: Request[] = [];
  const scheduled: number[] = [];
  const protectedWorker = {
    fetch: (request: Request) => {
      received.push(request);
      return new Response("api");
    },
  };
  const env: Record<string, unknown> = {
    ...config.vars,
    __ORGANISM_WORKER_0: protectedWorker,
    __ORGANISM_WORKER_1: {
      fetch: (request: Request) => {
        if (new URL(request.url).pathname === "/internal") return protectedWorker.fetch(request);
        received.push(request);
        return new Response("open");
      },
    },
    __ORGANISM_SCHEDULED_0: {
      run: ({ scheduledTime }: Controller) => {
        scheduled.push(scheduledTime);
        return {};
      },
    },
  };
  const router = await loadRouter(artifact.module?.content);
  return { router, env, received, scheduled };
};

const send = async (
  fixture: Awaited<ReturnType<typeof gatedRouter>>,
  host: string,
  headers: Record<string, string> = {},
  path = "/",
) => fixture.router.fetch(new Request(`http://${host}${path}`, { headers }), fixture.env);

const denied = (response: Response) => {
  expect(response.status).toBe(403);
  expect(response.headers.get("Cache-Control")).toBe("no-store");
};

describe("gated Worker ingress", () => {
  test("uses the resolved binding, including default and public hostname, not the Service label", async () => {
    const fixture = await gatedRouter();
    const caps = capHeader([grant({ group: "finance" })]);
    const allowed = { ...user("Sam@EXAMPLE.com"), ...caps };
    for (const host of [
      "api.ts.net",
      "unrecognized.ts.net",
      "constructor.ts.net",
      "public.example.test",
      "PUBLIC.example.test.:443",
    ]) {
      denied(await send(fixture, host, user("Sam@example.com")));
      expect(await (await send(fixture, host, allowed)).text()).toBe("api");
    }
    denied(await send(fixture, "unrecognized.ts.net", { ...user("blocked@example.com"), ...caps }));
    denied(
      await send(fixture, "unrecognized.ts.net", { ...user("Sam@example.com.evil.test"), ...caps }),
    );
    denied(await send(fixture, "unrecognized.ts.net", caps)); // a bare Group is not a principal
    denied(
      await send(fixture, "unrecognized.ts.net", capHeader([grant({ service: "ci" }, "open")])),
    );
    denied(
      await send(
        fixture,
        "unrecognized.ts.net",
        capHeader([grant({ service: "ci" }, "api", "another-app")]),
      ),
    );
    expect(await (await send(fixture, "public.ts.net")).text()).toBe("open");
    expect(await (await send(fixture, "open.ts.net", {}, "/internal")).text()).toBe("api");
    await fixture.router.scheduled(
      { cron: "* * * * *", scheduledTime: 1, noRetry: () => {} },
      fixture.env,
    );
    expect(fixture.scheduled).toEqual([1]);
  });

  test("malformed or ambiguous identity cannot satisfy a capability clause", async () => {
    const fixture = await gatedRouter();
    const machine = capHeader([grant({ service: "ci" })]);
    const cap = "Tailscale-App-Capabilities";
    const duplicate =
      '{"organism.dev/cap/access":[{"v":1,"app":"other","app":"shop","worker":"api","service":"ci"}]}';
    const malformed: Record<string, string>[] = [
      {},
      {
        "Cf-Access-Authenticated-User-Email": "Sam@example.com",
        "Cf-Access-Jwt-Assertion": "spoof",
      },
      { [cap]: "{}" },
      { [cap]: "" },
      { [cap]: "=".repeat(8193) },
      { [cap]: duplicate },
      { [cap]: machine[cap] + ", " + machine[cap] },
      { [cap]: "=?UTF-8?Q?hello?=" },
      capHeader([grant({ service: "ci", group: "payroll" })]),
      capHeader([
        grant({ service: "ci" }),
        { v: 2, app: "different", worker: "api", service: "ci" },
      ]),
      { ...machine, ...user("Sam@example.com, Sam@example.com") },
      { ...machine, ...user("") },
      { ...machine, ...user("=?UTF-8?Q?Sam?=@example.com") },
      { ...machine, ...user("Sam@éxample.com") },
      { ...machine, "Tailscale-Funnel-Request": "?1" },
    ];
    for (const header of malformed) denied(await send(fixture, "unknown.ts.net", header));
    expect(fixture.received).toHaveLength(0);
    expect(await (await send(fixture, "unknown.ts.net", machine)).text()).toBe("api");
    expect(fixture.received[0]?.headers.get("Cf-Access-Authenticated-User-Email")).toBeNull();
  });

  test("forwarding sanitizes claimed CF identity and preserves body and upgrade headers", async () => {
    const fixture = await gatedRouter();
    const spoof = {
      "Cf-Access-Authenticated-User-Email": "spoof@example.com",
      "Cf-Access-Jwt-Assertion": "spoof",
    };
    const headers = {
      ...spoof,
      ...user("Sam@EXAMPLE.com"),
      ...capHeader([grant({ group: "finance" })]),
    };
    await fixture.router.fetch(
      new Request("http://public.example.test/", { method: "POST", body: "payload", headers }),
      fixture.env,
    );
    const forwarded = fixture.received[0];
    expect(await forwarded?.text()).toBe("payload");
    expect(forwarded?.headers.get("Cf-Access-Authenticated-User-Email")).toBe("Sam@EXAMPLE.com");
    expect(forwarded?.headers.get("Cf-Access-Jwt-Assertion")).toBeNull();
    await send(fixture, "unknown.ts.net", {
      ...headers,
      Upgrade: "websocket",
      Connection: "Upgrade",
    });
    expect(fixture.received[1]?.headers.get("Upgrade")).toBe("websocket");
    await send(fixture, "open.ts.net", spoof);
    expect(fixture.received[2]?.headers.get("Cf-Access-Authenticated-User-Email")).toBeNull();
    expect(fixture.received[2]?.headers.get("Cf-Access-Jwt-Assertion")).toBeNull();
  });

  test("a missing entry, malformed rule, or dropped table cannot widen access", async () => {
    for (const change of [
      (env: Record<string, unknown>) => {
        delete env[ACCESS_VAR];
      },
      (env: Record<string, unknown>) => {
        env[ACCESS_VAR] = '{"version":9}';
      },
      (env: Record<string, unknown>) => {
        env[ACCESS_VAR] = String(env[ACCESS_VAR]).replace(
          '"kind\\\":\\\"capGroup',
          '"kind\\\":\\\"unknown',
        );
      },
      (env: Record<string, unknown>) => {
        env[ROUTES_VAR] = String(env[ROUTES_VAR]).replace("__ORGANISM_WORKER_0", "missing");
      },
    ]) {
      const fixture = await gatedRouter();
      change(fixture.env);
      denied(await send(fixture, "unknown.ts.net", capHeader([grant({ service: "ci" })])));
      expect(fixture.received).toHaveLength(0);
    }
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
