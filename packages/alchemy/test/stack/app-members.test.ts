// A root Commits its App again whenever the App's members, or their
// Artifacts, secrets, exposure or Access policies, differ from what it last
// Committed, even when nothing of the root's own changed: a deploy that
// reports success leaves none of a removed or changed member's old state
// served. `roots.test.ts` covers how several roots meet.
import { afterAll, describe, expect, test } from "bun:test";
import {
  api,
  attributes,
  commits,
  countingProxy,
  DEPLOY_TIMEOUT,
  expectSuccess,
  fetchHost,
  nodeAddress,
  ORGANISM,
  type Stack,
  stack,
  unique,
} from "./harness.ts";

/**
 * An `alchemy.run.ts` whose program is `body`.
 */
const program = (body: string) => `
import * as Alchemy from "alchemy";
import * as Cloudflare from "@alchemy.run/cloudflare";
import * as Output from "alchemy/Output";
import * as Effect from "effect/Effect";
import * as Redacted from "effect/Redacted";
import * as Organism from ${JSON.stringify(ORGANISM)};

const compatibility = { date: "2026-09-01" };

export default Alchemy.Stack(
  "OrganismTest",
  { providers: Organism.providers(), state: Organism.state() },
  Effect.gen(function* () {
    ${body}
  }),
);
`;

/**
 * A Worker module answering `<label>: ` and what `GREETER` answers.
 */
const caller = (label: string) => `export default {
  async fetch(request, env) {
    return new Response("${label}: " + (await (await env.GREETER.fetch(request)).text()));
  },
};`;

const greeterSource = (greeting: string) =>
  `export default { fetch() { return new Response("${greeting}"); } };`;

/**
 * Deploys `shop` through a proxy counting its Commits and refusing the
 * Artifacts whose body holds `refused`.
 */
const deployCounting = async (shop: Stack, refused?: string) => {
  const proxy = countingProxy(
    (method, pathname, body) =>
      method === "POST" &&
      pathname === "/artifacts" &&
      refused !== undefined &&
      body.includes(refused),
  );
  try {
    const run = await shop.deploy(proxy.env);
    return { run, commits: proxy.count(commits) };
  } finally {
    proxy.stop();
  }
};

/**
 * Checks that deploying `shop` again plans nothing and Commits nothing.
 */
const expectSettled = async (shop: Stack) => {
  const plan = await shop.plan();
  expectSuccess("alchemy plan", plan);
  expect(plan.output).toContain("Plan: no changes");
  const { run, commits } = await deployCounting(shop);
  expectSuccess("alchemy deploy", run);
  expect(commits).toBe(0);
};

const scriptsOf = async (app: string) =>
  (await api("GET", `/apps/${app}`)).body.workers.map((worker: any) => worker.script).sort();

describe("removing one of two roots", () => {
  const source = (roots: string[]) =>
    program(`const greeter = yield* Cloudflare.Worker("Greeter", { main: "./greeter.js", compatibility });
    ${roots
      .map(
        (root) =>
          `yield* Cloudflare.Worker("${root}", { main: "./${root}.js", compatibility, env: { GREETER: greeter, TOKEN: Redacted.make("token"), FLAGS: { b: 1, a: { d: 2, c: 3 } } } });`,
      )
      .join("\n    ")}`);
  const shop = stack({
    "alchemy.run.ts": source(["Api", "Web"]),
    "greeter.js": greeterSource("hello"),
    "Api.js": caller("api"),
    "Web.js": caller("web"),
  });
  afterAll(() => shop.dispose(), DEPLOY_TIMEOUT);

  let app = "";
  let greeter = "";
  /**
   * Checks that the App no longer serves the root whose script is `script`:
   * a request to its Host reaches the default script.
   */
  const expectDetached = async (script: string) => {
    expect(await scriptsOf(app)).toEqual([app, greeter].sort());
    expect((await fetchHost(app, `${script}.fake-tailnet.ts.net`)).body).toBe("api: hello");
  };

  test(
    "stops it being served in the same deploy, with one Commit",
    async () => {
      expectSuccess("alchemy deploy", await shop.deploy());
      app = (await attributes(shop.stage, "Api")).organism.app;
      greeter = (await attributes(shop.stage, "Greeter")).workerName;
      const web = (await attributes(shop.stage, "Web")).workerName;
      expect((await fetchHost(app, `${web}.fake-tailnet.ts.net`)).body).toBe("web: hello");
      shop.write("alchemy.run.ts", source(["Api"]));
      const { run, commits } = await deployCounting(shop);
      expectSuccess("alchemy deploy", run);
      expect(commits).toBe(1);
      await expectDetached(web);
      await expectSettled(shop);
    },
    DEPLOY_TIMEOUT,
  );

  test(
    "stops one the other root never Committed being served",
    async () => {
      // Only Web is new here, so it Commits alone.
      shop.write("alchemy.run.ts", source(["Api", "Web"]));
      expectSuccess("alchemy deploy", await shop.deploy());
      const web = (await attributes(shop.stage, "Web")).workerName;
      expect(await scriptsOf(app)).toContain(web);
      await expectSettled(shop);
      shop.write("alchemy.run.ts", source(["Api"]));
      const { run, commits } = await deployCounting(shop);
      expectSuccess("alchemy deploy", run);
      expect(commits).toBe(1);
      await expectDetached(web);
      await expectSettled(shop);
    },
    DEPLOY_TIMEOUT,
  );
});

describe("a callee bound by its pinned name", () => {
  const pinned = unique("greeter");
  const source = (options: { secret: string; root: boolean; greeterProps?: string }) =>
    program(`${
      options.root
        ? `const root = yield* Cloudflare.Worker("Api", { main: "./api.js", compatibility });
    yield* root.bind("Greeter", { bindings: [{ type: "service", name: "GREETER", service: "${pinned}" }] });`
        : ""
    }
    yield* Cloudflare.Worker("Greeter", {
      name: "${pinned}",
      main: "./greeter.js",
      compatibility,
      env: { TOKEN: Redacted.make("${options.secret}") },
      ${options.greeterProps ?? ""}
    });`);
  const shop = stack({
    "alchemy.run.ts": source({ secret: "first-secret", root: false }),
    "api.js": caller("api"),
    "greeter.js": "export default { fetch(request, env) { return new Response(env.TOKEN); } };",
  });
  afterAll(() => shop.dispose(), DEPLOY_TIMEOUT);
  const served = async () =>
    (
      await fetchHost(
        (await attributes(shop.stage, "Api")).organism.app,
        `${(await attributes(shop.stage, "Api")).workerName}.fake-tailnet.ts.net`,
      )
    ).body;

  test(
    "serves its rotated secret, then its changed code, in the same deploy",
    async () => {
      expectSuccess("alchemy deploy", await shop.deploy());
      shop.write("alchemy.run.ts", source({ secret: "first-secret", root: true }));
      expectSuccess("alchemy deploy", await shop.deploy());
      expect(await served()).toBe("api: first-secret");
      await expectSettled(shop);

      shop.write("alchemy.run.ts", source({ secret: "second-secret", root: true }));
      const rotated = await deployCounting(shop);
      expectSuccess("alchemy deploy", rotated.run);
      expect(rotated.commits).toBe(1);
      expect(await served()).toBe("api: second-secret");

      shop.write("greeter.js", greeterSource("changed"));
      const changed = await deployCounting(shop);
      expectSuccess("alchemy deploy", changed.run);
      expect(changed.commits).toBe(1);
      expect(await served()).toBe("api: changed");
      await expectSettled(shop);
    },
    DEPLOY_TIMEOUT,
  );

  test(
    "is selected along with the root that binds it",
    async () => {
      const alone = await shop.deploy({}, "--include", "Api");
      expect(alone.exitCode).not.toBe(0);
      expect(alone.output).toContain("unselected dependency 'Greeter'");
      expectSuccess(
        "alchemy deploy",
        await shop.deploy({}, "--include", "Api", "--include", "Greeter"),
      );
    },
    DEPLOY_TIMEOUT,
  );

  test(
    "is refused when it waits on the root that binds it, naming both",
    async () => {
      shop.write(
        "alchemy.run.ts",
        source({ secret: "second-secret", root: true, greeterProps: "tags: [root.workerName]," }),
      );
      const plan = await shop.plan();
      expect(plan.exitCode).not.toBe(0);
      expect(plan.output).toContain("Worker Api binds Worker Greeter by its name");
    },
    DEPLOY_TIMEOUT,
  );
});

describe("a callee bound by an expression over its workerId", () => {
  const source = (service: string, secret: string, greeterProps = "") =>
    program(`const root = yield* Cloudflare.Worker("Api", { main: "./api.js", compatibility });
    const greeter = yield* Cloudflare.Worker("Greeter", {
      main: "./greeter.js",
      compatibility,
      env: { TOKEN: Redacted.make("${secret}") },
      ${greeterProps}
    });
    yield* root.bind("Greeter", { bindings: [{ type: "service", name: "GREETER", service: ${service} }] });`);
  const mapped = "Output.map(greeter.workerId, (id) => id)";
  const shop = stack({
    "alchemy.run.ts": source(mapped, "first-secret"),
    "api.js": caller("api"),
    "greeter.js": "export default { fetch(request, env) { return new Response(env.TOKEN); } };",
  });
  afterAll(() => shop.dispose(), DEPLOY_TIMEOUT);

  test(
    "serves its rotated secret in the same deploy",
    async () => {
      expectSuccess("alchemy deploy", await shop.deploy());
      const { app } = (await attributes(shop.stage, "Api")).organism;
      for (const [index, service] of [
        mapped,
        "Output.interpolate`${greeter.workerId}`",
        '(yield* Cloudflare.Worker.ref("Greeter")).workerId',
      ].entries()) {
        const secret = `rotated-secret-${index}`;
        shop.write("alchemy.run.ts", source(service, secret));
        const { run, commits } = await deployCounting(shop);
        expectSuccess("alchemy deploy", run);
        expect(commits).toBe(1);
        expect((await fetchHost(app, "elsewhere.example")).body).toBe(`api: ${secret}`);
      }
      await expectSettled(shop);
      for (const service of ["greeter.workerName", "greeter.workerId"]) {
        shop.write("alchemy.run.ts", source(service, "rotated-secret-2"));
        await expectSettled(shop);
      }
    },
    DEPLOY_TIMEOUT,
  );

  test(
    "is refused when it waits on the root that binds it",
    async () => {
      for (const service of ["greeter.workerId", mapped]) {
        shop.write("alchemy.run.ts", source(service, "late-secret", "tags: [root.workerName],"));
        const plan = await shop.plan();
        expect(plan.exitCode).not.toBe(0);
        expect(plan.output).toContain("Worker Api binds Worker Greeter by its name");
      }
    },
    DEPLOY_TIMEOUT,
  );
});

for (const [how, serviceTo, roots] of [
  [
    "their pinned names, each under a root of its own",
    (_: string, pinned: string) => `"${pinned}"`,
    { Api: "mid.workerName", Web: "greeter.workerName" },
  ],
  ["their workerIds", (worker: string) => `${worker}.workerId`, { Api: "mid.workerName" }],
  [
    "their pinned names, as their root does",
    (_: string, pinned: string) => `"${pinned}"`,
    { Api: undefined },
  ],
] as const)
  describe(`two callees binding each other by ${how}`, () => {
    const [greeter, mid] = [unique("greeter"), unique("mid")];
    const bind = (caller: string, name: string, service: string) =>
      `yield* ${caller}.bind("${name}", { bindings: [{ type: "service", name: "${name}", service: ${service} }] });`;
    const source = (secret: string) =>
      program(`const worker = (id, main, name) => Cloudflare.Worker(id, {
      name,
      main,
      compatibility,
      env: { TOKEN: Redacted.make("${secret}") },
    });
    const greeter = yield* worker("Greeter", "./greeter.js", "${greeter}");
    const mid = yield* worker("Mid", "./mid.js", "${mid}");
    ${bind("greeter", "MID", serviceTo("mid", mid))}
    ${bind("mid", "GREETER", serviceTo("greeter", greeter))}
    ${Object.entries(roots)
      .map(
        ([
          root,
          service,
        ]) => `const ${root} = yield* Cloudflare.Worker("${root}", { main: "./api.js", compatibility });
    ${bind(root, "GREETER", service ?? `"${mid}"`)}`,
      )
      .join("\n    ")}`);
    const shop = stack({
      "alchemy.run.ts": source("first-secret"),
      "api.js": caller("api"),
      "mid.js": `export default {
  async fetch(request, env) {
    return new Response(env.TOKEN + " " + (await (await env.GREETER.fetch(request)).text()));
  },
};`,
      "greeter.js": "export default { fetch(request, env) { return new Response(env.TOKEN); } };",
    });
    afterAll(() => shop.dispose(), DEPLOY_TIMEOUT);

    /**
     * Checks that deploying again Commits nothing. Alchemy can't settle what
     * two Workers reading each other's outputs expose, their `workerId`
     * included, so it plans an update for their root each time.
     */
    const expectUncommitted = async () => {
      const { run, commits } = await deployCounting(shop);
      expectSuccess("alchemy deploy", run);
      expect(commits).toBe(0);
    };

    test(
      "serves the rotated secrets of both in the same deploy",
      async () => {
        expectSuccess("alchemy deploy", await shop.deploy());
        const { app } = (await attributes(shop.stage, "Api")).organism;
        const served = async () => (await fetchHost(app, "elsewhere.example")).body;
        expect(await served()).toBe("api: first-secret first-secret");
        await expectUncommitted();
        shop.write("alchemy.run.ts", source("second-secret"));
        const { run, commits } = await deployCounting(shop);
        expectSuccess("alchemy deploy", run);
        expect(commits).toBe(1);
        expect(await served()).toBe("api: second-secret second-secret");
        await expectUncommitted();
      },
      DEPLOY_TIMEOUT,
    );
  });

describe("a callee a resource between it and its root reads", () => {
  const pinned = unique("greeter");
  const bind = (caller: string, name: string, service: string) =>
    `yield* ${caller}.bind("${name}", { bindings: [{ type: "service", name: "${name}", service: ${service} }] });`;
  const bindTitles = (caller: string) =>
    `yield* ${caller}.bind("Titles", { bindings: [{ type: "kv_namespace", name: "TITLES", namespaceId: titles.namespaceId }] });`;
  // The namespace waits on Greeter's name, but its id stays the same when
  // Greeter changes, so who reads the id doesn't wait on Greeter.
  const source = (secret: string, rootProps: string, bindings: string) =>
    program(`const greeter = yield* Cloudflare.Worker("Greeter", {
      name: "${pinned}",
      main: "./greeter.js",
      compatibility,
      env: { TOKEN: Redacted.make("${secret}") },
    });
    const titles = yield* Cloudflare.KV.Namespace("Titles", { title: greeter.workerName });
    const root = yield* Cloudflare.Worker("Api", { main: "./api.js", compatibility, ${rootProps} });
    ${bindings}`);
  const mid = 'const mid = yield* Cloudflare.Worker("Mid", { main: "./mid.js", compatibility });';
  const forms: [string, string][] = [
    ["", `${bind("root", "GREETER", "greeter.workerId")}\n${bindTitles("root")}`],
    ["", `${bind("root", "GREETER", `"${pinned}"`)}\n${bindTitles("root")}`],
    ["tags: [titles.namespaceId],", bind("root", "GREETER", "greeter.workerId")],
    [
      "",
      [
        mid,
        bind("mid", "GREETER", "greeter.workerId"),
        bindTitles("mid"),
        bind("root", "GREETER", "mid.workerName"),
      ].join("\n"),
    ],
  ];
  const shop = stack({
    "alchemy.run.ts": source("first-secret", ...forms[0]!),
    "api.js": caller("api"),
    "mid.js": caller("mid"),
    "greeter.js": "export default { fetch(request, env) { return new Response(env.TOKEN); } };",
  });
  afterAll(() => shop.dispose(), DEPLOY_TIMEOUT);

  test(
    "serves its rotated secret in the same deploy",
    async () => {
      for (const [index, form] of forms.entries()) {
        shop.write("alchemy.run.ts", source(`first-secret-${index}`, ...form));
        expectSuccess("alchemy deploy", await shop.deploy());
        shop.write("alchemy.run.ts", source(`rotated-secret-${index}`, ...form));
        const { run, commits } = await deployCounting(shop);
        expectSuccess("alchemy deploy", run);
        expect(commits).toBe(1);
        const { app } = (await attributes(shop.stage, "Api")).organism;
        expect((await fetchHost(app, "elsewhere.example")).body).toEndWith(
          `: rotated-secret-${index}`,
        );
        await expectSettled(shop);
      }
    },
    DEPLOY_TIMEOUT,
  );
});

describe("two roots each binding by name a callee that waits on the other", () => {
  const [greeter, mid] = [unique("greeter"), unique("mid")];
  const declarations = {
    web: 'const web = yield* Cloudflare.Worker("Web", { main: "./web.js", compatibility });',
    api: 'const api = yield* Cloudflare.Worker("Api", { main: "./api.js", compatibility });',
    greeter: `const greeter = yield* Cloudflare.Worker("Greeter", { name: "${greeter}", main: "./other.js", compatibility, tags: crossed ? [web.workerName] : [] });`,
    mid: `const mid = yield* Cloudflare.Worker("Mid", { name: "${mid}", main: "./other.js", compatibility, tags: crossed ? [api.workerName] : [] });`,
  };
  const bind = (root: string, service: string) =>
    `yield* ${root}.bind("Greeter", { bindings: [
      { type: "service", name: "GREETER", service: ${service} },
      { type: "service", name: "OTHER", service: other.workerName },
    ] });`;
  const source = (
    order: (keyof typeof declarations)[],
    { Api, Web }: { Api: string; Web: string },
    crossed = true,
  ) =>
    program(`const crossed = ${crossed};
    const other = yield* Cloudflare.Worker("Other", { main: "./other.js", compatibility });
    ${order.map((id) => declarations[id]).join("\n    ")}
    ${bind("api", Api)}
    ${bind("web", Web)}`);
  const literals = { Api: `"${greeter}"`, Web: `"${mid}"` };
  const shop = stack({
    "alchemy.run.ts": source(["web", "api", "greeter", "mid"], literals, false),
    "api.js": caller("api"),
    "web.js": caller("web"),
    "other.js": greeterSource("hello"),
  });
  afterAll(() => shop.dispose(), DEPLOY_TIMEOUT);

  test(
    "is refused in planning, whichever is declared first, naming who waits on whom",
    async () => {
      expectSuccess("alchemy deploy", await shop.deploy());
      for (const order of [
        ["web", "api", "greeter", "mid"],
        ["api", "mid", "web", "greeter"],
      ] as const) {
        // Only the workerIds are references of their own.
        for (const [services, refusal] of [
          [
            literals,
            "Worker Web binds Worker Mid by its name (service binding GREETER), and Worker Mid waits on an output of Worker Api, which waits on Worker Greeter, which waits on Worker Web",
          ],
          [
            { Api: "greeter.workerId", Web: "mid.workerId" },
            "Worker Api binds Worker Greeter by its name (service binding GREETER), and Worker Greeter waits on an output of Worker Web, which waits on Worker Mid, which waits on Worker Api",
          ],
        ] as const) {
          shop.write("alchemy.run.ts", source([...order], services));
          // Waits that form a cycle would leave it planning for good.
          const deploy = shop.startDeploy();
          const hung = setTimeout(deploy.kill, 60_000);
          const { exitCode, output } = await deploy.done.finally(() => clearTimeout(hung));
          expect(exitCode).not.toBe(0);
          expect(output).toContain(refusal);
        }
      }
    },
    DEPLOY_TIMEOUT,
  );
});

for (const [how, serviceOf] of [
  ["its pinned name", (pinned: string) => `"${pinned}"`],
  ["its mapped workerId", () => "Output.map(greeter.workerId, (id) => id)"],
] as const)
  describe(`a callee bound by ${how} with an Access policy`, () => {
    const pinned = unique("gated");
    const source = (email: string) =>
      program(`const root = yield* Cloudflare.Worker("Api", { main: "./api.js", compatibility });
    const policy = yield* Cloudflare.Access.Policy("TeamOnly", {
      decision: "allow",
      include: [{ email: { email: "${email}" } }],
    });
    const greeter = yield* Cloudflare.Worker("Greeter", {
      name: "${pinned}",
      main: "./greeter.js",
      compatibility,
      access: { policies: [policy.policyId] },
    });
    yield* root.bind("Greeter", { bindings: [{ type: "service", name: "GREETER", service: ${serviceOf(pinned)} }] });`);
    const shop = stack({
      "alchemy.run.ts": source("sam@example.com"),
      "api.js": caller("api"),
      "greeter.js": greeterSource("hello"),
    });
    afterAll(() => shop.dispose(), DEPLOY_TIMEOUT);

    /**
     * Deploys through a proxy that records the Access policies each Commit
     * carries. A gated Commit needs the Landlock sandbox, so without it the
     * proxy reports one and Commits the Workers ungated.
     */
    const deployGated = async (landlock: boolean) => {
      const policies: string[] = [];
      const server = Bun.serve({
        port: 0,
        hostname: "127.0.0.1",
        idleTimeout: 0,
        fetch: async (request) => {
          const { pathname, search } = new URL(request.url);
          let body = request.method === "GET" ? undefined : await request.text();
          // Greeter stages late, so a root that doesn't wait on it is caught.
          if (pathname === "/artifacts" && body?.includes("hello")) await Bun.sleep(1500);
          if (commits(request.method, pathname)) {
            const commit = JSON.parse(body!);
            for (const worker of commit.workers) {
              if (worker.access !== undefined) policies.push(worker.access.policy);
              if (!landlock) delete worker.access;
            }
            body = JSON.stringify(commit);
          }
          const headers = new Headers(request.headers);
          headers.delete("content-length");
          const response = await fetch(`${process.env.ORGANISM_URL}${pathname}${search}`, {
            method: request.method,
            headers,
            body,
          });
          if (landlock || pathname !== "/status") return response;
          const status = (await response.json()) as any;
          return Response.json({ ...status, sandbox: { ...status.sandbox, mode: "landlock" } });
        },
      });
      try {
        const run = await shop.deploy({ ORGANISM_URL: `http://127.0.0.1:${server.port}` });
        return { run, policies };
      } finally {
        server.stop(true);
      }
    };

    test(
      "Commits its tightened policy in the same deploy",
      async () => {
        const landlock = (await api("GET", "/status")).body.sandbox?.mode === "landlock";
        const first = await deployGated(landlock);
        expectSuccess("alchemy deploy", first.run);
        expect(first.policies).toHaveLength(1);
        expect(first.policies[0]).toContain("sam@example.com");

        shop.write("alchemy.run.ts", source("kim@example.com"));
        const tightened = await deployGated(landlock);
        expectSuccess("alchemy deploy", tightened.run);
        expect(tightened.policies).toHaveLength(1);
        expect(tightened.policies[0]).toContain("kim@example.com");
        expect(tightened.policies[0]).not.toContain("sam@example.com");
        if (landlock) {
          const { app } = (await attributes(shop.stage, "Api")).organism;
          const reach = async (login: string) =>
            (
              await fetch(`http://${await nodeAddress(app)}/`, {
                headers: { Host: `${pinned}.fake-tailnet.ts.net`, "Tailscale-User-Login": login },
                signal: AbortSignal.timeout(5000),
              })
            ).status;
          expect(await reach("sam@example.com")).toBe(403);
          expect(await reach("kim@example.com")).toBe(200);
        }

        const again = await deployGated(landlock);
        expectSuccess("alchemy deploy", again.run);
        expect(again.policies).toEqual([]);
      },
      DEPLOY_TIMEOUT,
    );
  });

describe("a deploy that stops before the root reconciles", () => {
  const source = (secret: string, mailer = false) =>
    program(`const greeter = yield* Cloudflare.Worker("Greeter", {
      main: "./greeter.js",
      compatibility,
      env: { TOKEN: Redacted.make("${secret}") },
    });
    ${mailer ? 'const mailer = yield* Cloudflare.Worker("Mailer", { main: "./mailer.js", compatibility });' : ""}
    yield* Cloudflare.Worker("Api", {
      main: "./api.js",
      compatibility,
      env: { GREETER: greeter${mailer ? ", MAILER: mailer" : ""} },
    });`);
  const shop = stack({
    "alchemy.run.ts": source("first-secret"),
    "api.js": caller("api"),
    "greeter.js": "export default { fetch(request, env) { return new Response(env.TOKEN); } };",
    "mailer.js": greeterSource("unstageable"),
  });
  afterAll(() => shop.dispose(), DEPLOY_TIMEOUT);

  test(
    "is completed by the next one, though nothing changed since",
    async () => {
      expectSuccess("alchemy deploy", await shop.deploy());
      const { app } = (await attributes(shop.stage, "Api")).organism;
      const served = async () => (await fetchHost(app, "elsewhere.example")).body;
      expect(await served()).toBe("api: first-secret");

      // Greeter settles, then Mailer's failure keeps Api from reconciling.
      shop.write("alchemy.run.ts", source("second-secret", true));
      const stopped = await deployCounting(shop, "unstageable");
      expect(stopped.run.exitCode).not.toBe(0);
      expect(stopped.commits).toBe(0);
      expect(await served()).toBe("api: first-secret");

      shop.write("alchemy.run.ts", source("second-secret"));
      const { run, commits } = await deployCounting(shop);
      expectSuccess("alchemy deploy", run);
      expect(commits).toBe(1);
      expect(await served()).toBe("api: second-secret");
      await expectSettled(shop);
    },
    DEPLOY_TIMEOUT,
  );
});
