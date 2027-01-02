// Workers joined by service bindings are one App, as Workers binding each
// other share one account on Cloudflare: the root Commits every Worker
// together, each Worker with `workersDev` on gets its own Service, and the
// primary Worker answers Hosts naming no Worker.
import { afterAll, describe, expect, test } from "bun:test";
import { request } from "node:http";
import {
  DEPLOY_TIMEOUT,
  ORGANISM,
  api,
  attributes,
  commits,
  countingProxy,
  expectSuccess,
  keys,
  memoryBudgetMb,
  nodeAddress,
  pollUntil,
  stack,
  tailscaleEnabled,
  tailscaleService,
  stackSource,
} from "./harness.ts";

// The daemon's default service tags.
const DEFAULT_TAGS = ["tag:organism-svc"];

// The MagicDNS suffix the fake tailnet reports.
const SUFFIX = "fake-tailnet.ts.net";

/**
 * The source of an `alchemy.run.ts` declaring `body`, a Worker `Api` that
 * binds the Worker `Greeter` as `GREETER`, and returning Api's `url`.
 */
const componentSource = (body = "") => `
import * as Alchemy from "alchemy";
import * as Cloudflare from "@alchemy.run/cloudflare";
import * as Effect from "effect/Effect";
import * as Organism from ${JSON.stringify(ORGANISM)};

export default Alchemy.Stack(
  "OrganismTest",
  { providers: Organism.providers(), state: Organism.state() },
  Effect.gen(function* () {
    const greeter = yield* Cloudflare.Worker("Greeter", {
      main: "./greeter.js",
      compatibility: { date: "2026-09-01" },
    });
    const api = yield* Cloudflare.Worker("Api", {
      main: "./api.js",
      compatibility: { date: "2026-09-01" },
      env: { GREETER: greeter },
    });
    ${body}
    return { url: api.url };
  }),
);
`;

const API = `export default {
  async fetch(request, env) {
    if (new URL(request.url).pathname === "/greet") {
      return new Response("api: " + (await (await env.GREETER.fetch(request)).text()));
    }
    return new Response("api " + request.headers.get("Host"));
  },
};`;

const greeterSource = (greeting: string) =>
  `export default { fetch(request) { return new Response("${greeting} " + request.headers.get("Host")); } };`;

/**
 * Sends `GET route` to the App `name`'s Node with the Host `host`, as
 * Tailscale Serve does for a request to one of its Services.
 */
const fetchAs = async (name: string, host: string, route = "/") => {
  const [hostname, port] = (await nodeAddress(name)).split(":");
  return new Promise<string>((resolve, reject) => {
    request({ hostname, port, path: route, headers: { host } }, (response) => {
      let body = "";
      response.on("data", (chunk) => (body += chunk));
      response.on("end", () => resolve(body));
    })
      .on("error", reject)
      .end();
  });
};

describe("a Worker binding another", () => {
  const shop = stack({
    "alchemy.run.ts": componentSource(),
    "api.js": API,
    "greeter.js": greeterSource("hello"),
  });
  afterAll(() => shop.dispose(), DEPLOY_TIMEOUT);

  let name = "";
  let greeter = "";
  // The callee's Artifact as the App last Committed it.
  let committed = "";
  /**
   * The callee's own URL: its Service's with Tailscale, none without, since
   * the Node's loopback URL serves the primary Worker.
   */
  const expectGreeterUrl = async () => {
    const attrs = await attributes(shop.stage, "Greeter");
    expect(attrs.url).toBe(tailscaleEnabled ? `https://${greeter}.${SUFFIX}` : undefined);
    expect(attrs.urls).toEqual(tailscaleEnabled ? [`https://${greeter}.${SUFFIX}`] : []);
  };
  const greeterArtifact = async () =>
    (await api("GET", `/apps/${name}`)).body.workers.find(
      (worker: any) => worker.script === greeter,
    )?.artifact;

  test(
    "deploys both as one App named after the caller, each on its own Service",
    async () => {
      expectSuccess("alchemy deploy", await shop.deploy());
      name = (await attributes(shop.stage, "Api")).workerName;
      greeter = (await attributes(shop.stage, "Greeter")).workerName;
      // The callee has no App of its own.
      expect((await api("GET", `/apps/${greeter}`)).status).toBe(404);
      const view = (await api("GET", `/apps/${name}`)).body;
      committed = await greeterArtifact();
      expect(view.defaultScript).toBe(name);
      expect(view.workers.map((worker: any) => worker.script)).toEqual([greeter, name]);
      if (tailscaleEnabled) {
        expect(view.workers.map((worker: any) => worker.service?.service)).toEqual([
          `svc:${greeter}`,
          `svc:${name}`,
        ]);
      }
      expect(await fetchAs(name, `${greeter}.fake-tailnet.ts.net`)).toBe(
        `hello ${greeter}.fake-tailnet.ts.net`,
      );
      expect(await fetchAs(name, `${name}.fake-tailnet.ts.net`)).toBe(
        `api ${name}.fake-tailnet.ts.net`,
      );
      // A Host naming no Worker reaches the primary Worker.
      expect(await fetchAs(name, "elsewhere.example")).toBe("api elsewhere.example");
      expect(await fetchAs(name, "elsewhere.example", "/greet")).toBe(
        "api: hello elsewhere.example",
      );
      // The callee reconciled before its App existed.
      await expectGreeterUrl();
    },
    DEPLOY_TIMEOUT,
  );

  test(
    "plans no change when nothing changed",
    async () => {
      const plan = await shop.plan();
      expectSuccess("alchemy plan", plan);
      expect(plan.output).toContain("Plan: no changes");
    },
    DEPLOY_TIMEOUT,
  );

  test(
    "keeps the callee's URL through a deploy that changes nothing",
    async () => {
      expectSuccess("alchemy deploy", await shop.deploy());
      await expectGreeterUrl();
    },
    DEPLOY_TIMEOUT,
  );

  test(
    "Commits the App when only the callee changed",
    async () => {
      shop.write("greeter.js", greeterSource("howdy"));
      const plan = await shop.plan();
      expectSuccess("alchemy plan", plan);
      expect(plan.output).toContain("[Api] update");
      expectSuccess("alchemy deploy", await shop.deploy());
      expect(await greeterArtifact()).not.toBe(committed);
      expect(await fetchAs(name, `${greeter}.fake-tailnet.ts.net`)).toBe(
        `howdy ${greeter}.fake-tailnet.ts.net`,
      );
    },
    DEPLOY_TIMEOUT,
  );

  test(
    "keeps the App's name and Prefix when a new caller joins it",
    async () => {
      shop.write(
        "alchemy.run.ts",
        componentSource(`yield* Cloudflare.Worker("Front", {
      main: "./front.js",
      compatibility: { date: "2026-09-01" },
      env: { API: api },
    });`),
      );
      shop.write("front.js", greeterSource("front"));
      expectSuccess("alchemy deploy", await shop.deploy());
      const front = (await attributes(shop.stage, "Front")).workerName;
      expect((await api("GET", `/apps/${front}`)).status).toBe(404);
      const view = (await api("GET", `/apps/${name}`)).body;
      // The primary Worker stays the primary Worker, though Front is the root now.
      expect(view.defaultScript).toBe(name);
      expect(view.workers.map((worker: any) => worker.script)).toEqual([greeter, name, front]);
      expect(await fetchAs(name, `${front}.fake-tailnet.ts.net`)).toBe(
        `front ${front}.fake-tailnet.ts.net`,
      );
      expect(await fetchAs(name, "elsewhere.example")).toBe("api elsewhere.example");
      // The App, and so its Prefix, kept its name.
      expect(await keys(name)).not.toBeEmpty();
    },
    DEPLOY_TIMEOUT,
  );

  test(
    "destroy deletes the App and its Prefix",
    async () => {
      expectSuccess("alchemy destroy", await shop.destroy());
      expect((await api("GET", `/apps/${name}`)).status).toBe(404);
      expect(await keys(name)).toBeEmpty();
    },
    DEPLOY_TIMEOUT,
  );
});

describe("a new callee bound into an App", () => {
  /**
   * The source of an `alchemy.run.ts` declaring a Worker `Api` that binds
   * the Worker `Greeter` and, with `mailer`, a Worker `Mailer` too.
   */
  const source = ({ mailer }: { mailer: boolean }) => `
import * as Alchemy from "alchemy";
import * as Cloudflare from "@alchemy.run/cloudflare";
import * as Effect from "effect/Effect";
import * as Organism from ${JSON.stringify(ORGANISM)};

export default Alchemy.Stack(
  "OrganismTest",
  { providers: Organism.providers(), state: Organism.state() },
  Effect.gen(function* () {
    const greeter = yield* Cloudflare.Worker("Greeter", {
      main: "./greeter.js",
      compatibility: { date: "2026-09-01" },
    });
    ${
      mailer
        ? `const mailer = yield* Cloudflare.Worker("Mailer", {
      main: "./mailer.js",
      compatibility: { date: "2026-09-01" },
    });`
        : ""
    }
    yield* Cloudflare.Worker("Api", {
      main: "./api.js",
      compatibility: { date: "2026-09-01" },
      env: { GREETER: greeter${mailer ? ", MAILER: mailer" : ""} },
    });
    return {};
  }),
);
`;
  const shop = stack({
    "alchemy.run.ts": source({ mailer: false }),
    "api.js": API,
    "greeter.js": greeterSource("hello"),
    "mailer.js": greeterSource("mail"),
  });
  afterAll(() => shop.dispose(), DEPLOY_TIMEOUT);

  test(
    "Commits the App once with the callee its deploy creates",
    async () => {
      expectSuccess("alchemy deploy", await shop.deploy());
      const name = (await attributes(shop.stage, "Api")).workerName;
      shop.write("alchemy.run.ts", source({ mailer: true }));
      const proxy = countingProxy();
      try {
        expectSuccess("alchemy deploy", await shop.deploy(proxy.env));
        expect(proxy.count(commits)).toBe(1);
      } finally {
        proxy.stop();
      }
      const mailer = (await attributes(shop.stage, "Mailer")).workerName;
      expect((await api("GET", `/apps/${mailer}`)).status).toBe(404);
      expect(
        (await api("GET", `/apps/${name}`)).body.workers.map((worker: any) => worker.script),
      ).toContain(mailer);
      expect(await fetchAs(name, `${mailer}.fake-tailnet.ts.net`)).toBe(
        `mail ${mailer}.fake-tailnet.ts.net`,
      );
      const plan = await shop.plan();
      expectSuccess("alchemy plan", plan);
      expect(plan.output).toContain("Plan: no changes");
    },
    DEPLOY_TIMEOUT,
  );
});

describe("removing Workers of an App", () => {
  /**
   * The source of an `alchemy.run.ts` declaring the Worker `Greeter` and,
   * with `api`, a Worker `Api` binding it and, with `leaf`, a Worker `Leaf`
   * that Api binds too.
   */
  const source = ({ api, leaf }: { api: boolean; leaf: boolean }) => `
import * as Alchemy from "alchemy";
import * as Cloudflare from "@alchemy.run/cloudflare";
import * as Effect from "effect/Effect";
import * as Organism from ${JSON.stringify(ORGANISM)};

export default Alchemy.Stack(
  "OrganismTest",
  { providers: Organism.providers(), state: Organism.state() },
  Effect.gen(function* () {
    const greeter = yield* Cloudflare.Worker("Greeter", {
      main: "./greeter.js",
      compatibility: { date: "2026-09-01" },
    });
    ${
      leaf
        ? `const leaf = yield* Cloudflare.Worker("Leaf", {
      main: "./leaf.js",
      compatibility: { date: "2026-09-01" },
    });`
        : ""
    }
    ${
      api
        ? `yield* Cloudflare.Worker("Api", {
      main: "./api.js",
      compatibility: { date: "2026-09-01" },
      env: { GREETER: greeter${leaf ? ", LEAF: leaf" : ""} },
    });`
        : ""
    }
    return { url: greeter.url };
  }),
);
`;
  const shop = stack({
    "alchemy.run.ts": source({ api: true, leaf: true }),
    "api.js": API,
    "greeter.js": greeterSource("hello"),
    "leaf.js": greeterSource("leaf"),
  });
  afterAll(() => shop.dispose(), DEPLOY_TIMEOUT);

  let name = "";
  let greeter = "";
  const scripts = async () =>
    (await api("GET", `/apps/${name}`)).body.workers.map((worker: any) => worker.script);

  test(
    "deploys three Workers as one App",
    async () => {
      expectSuccess("alchemy deploy", await shop.deploy());
      name = (await attributes(shop.stage, "Api")).workerName;
      greeter = (await attributes(shop.stage, "Greeter")).workerName;
      expect(await scripts()).toHaveLength(3);
      expect(await keys(name)).not.toBeEmpty();
    },
    DEPLOY_TIMEOUT,
  );

  test(
    "leaves a removed leaf out of the next Commit and keeps the App's data",
    async () => {
      shop.write("alchemy.run.ts", source({ api: true, leaf: false }));
      expectSuccess("alchemy deploy", await shop.deploy());
      expect(await scripts()).toEqual([greeter, name]);
      expect(await keys(name)).not.toBeEmpty();
      expect(await fetchAs(name, "elsewhere.example", "/greet")).toBe(
        "api: hello elsewhere.example",
      );
    },
    DEPLOY_TIMEOUT,
  );

  test(
    "keeps the App's name and Prefix when its primary Worker is removed, passing it the default Host",
    async () => {
      shop.write("alchemy.run.ts", source({ api: false, leaf: false }));
      expectSuccess("alchemy deploy", await shop.deploy());
      expect((await api("GET", `/apps/${greeter}`)).status).toBe(404);
      const view = (await api("GET", `/apps/${name}`)).body;
      expect(view.defaultScript).toBe(greeter);
      expect(view.workers.map((worker: any) => worker.script)).toEqual([greeter]);
      expect(await keys(name)).not.toBeEmpty();
      expect(await fetchAs(name, "elsewhere.example")).toBe("hello elsewhere.example");
    },
    DEPLOY_TIMEOUT,
  );

  test(
    "destroy deletes the App and its Prefix",
    async () => {
      expectSuccess("alchemy destroy", await shop.destroy());
      expect((await api("GET", `/apps/${name}`)).status).toBe(404);
      expect(await keys(name)).toBeEmpty();
    },
    DEPLOY_TIMEOUT,
  );
});

describe("`organism` settings on the Workers of an App", () => {
  // Explicit limits sized to the host budget: in CI the daemon measures the whole
  // job cgroup, so a fixed small limit would leave the Node shedding load.
  const memoryMb = memoryBudgetMb / 2;
  const changedMemoryMb = (memoryBudgetMb * 3) / 8;
  /**
   * The source of an `alchemy.run.ts` declaring a Worker `Api` that binds
   * the Worker `Greeter`, whose props carry `greeter`, returning the App's
   * name as Api reports it.
   */
  const source = (greeter: string) => `
import * as Alchemy from "alchemy";
import * as Cloudflare from "@alchemy.run/cloudflare";
import * as Effect from "effect/Effect";
import * as Organism from ${JSON.stringify(ORGANISM)};

export default Alchemy.Stack(
  "OrganismTest",
  { providers: Organism.providers(), state: Organism.state() },
  Effect.gen(function* () {
    const greeter = yield* Cloudflare.Worker("Greeter", {
      main: "./greeter.js",
      compatibility: { date: "2026-09-01" },
      ${greeter}
    });
    const api = yield* Cloudflare.Worker("Api", {
      main: "./api.js",
      compatibility: { date: "2026-09-01" },
      env: { GREETER: greeter },
    });
    return { app: Organism.attributesOf(api).app };
  }),
);
`;
  const shop = stack({
    "alchemy.run.ts": source(
      `organism: { memoryMb: ${memoryMb}, nodeEnv: { ORGANISM_TEST: "greeter" }, tailscale: { tags: ["tag:greeter"] } },`,
    ),
    "api.js": API,
    "greeter.js": greeterSource("hello"),
  });
  afterAll(() => shop.dispose(), DEPLOY_TIMEOUT);

  let name = "";
  let greeter = "";
  /**
   * The tags each of the App's Workers sets for its Service, by script;
   * none for one on the daemon's default.
   */
  const tagsOf = async () =>
    Object.fromEntries(
      (await api("GET", `/apps/${name}`)).body.workers.map((worker: any) => [
        worker.script,
        worker.service?.tags,
      ]),
    );
  /**
   * Waits until the fake Tailscale API defines `svc:<script>` with `tags`.
   */
  const definedTags = (script: string, tags: string[]) =>
    pollUntil(
      async () => (await tailscaleService(`svc:${script}`))?.tags,
      (seen) => JSON.stringify(seen) === JSON.stringify(tags),
      { timeoutMs: 30_000, intervalMs: 250 },
    );

  test(
    "applies a member's App-wide settings to the App and its tags to its own Service",
    async () => {
      expectSuccess("alchemy deploy", await shop.deploy());
      name = (await attributes(shop.stage, "Api")).workerName;
      greeter = (await attributes(shop.stage, "Greeter")).workerName;
      const view = (await api("GET", `/apps/${name}`)).body;
      expect(view.memoryMb).toBe(memoryMb);
      expect(view.env).toEqual({ ORGANISM_TEST: "greeter" });
      expect(
        (await api("GET", `/state/stacks/OrganismTest/stages/${shop.stage}/output`)).body.app,
      ).toBe(name);
      if (tailscaleEnabled) {
        const tags = await tagsOf();
        expect(tags[greeter]).toEqual(["tag:greeter"]);
        expect(tags[name]).toBeUndefined();
        expect(await definedTags(greeter, ["tag:greeter"])).toEqual(["tag:greeter"]);
        expect(await definedTags(name, DEFAULT_TAGS)).toEqual(DEFAULT_TAGS);
      }
    },
    DEPLOY_TIMEOUT,
  );

  test(
    "plans no change when nothing changed",
    async () => {
      const plan = await shop.plan();
      expectSuccess("alchemy plan", plan);
      expect(plan.output).toContain("Plan: no changes");
    },
    DEPLOY_TIMEOUT,
  );

  test(
    "updates the App in place when a setting changes",
    async () => {
      shop.write(
        "alchemy.run.ts",
        source(
          `organism: { memoryMb: ${changedMemoryMb}, recordRequests: false, tailscale: { tags: ["tag:web"] } },`,
        ),
      );
      const plan = await shop.plan();
      expectSuccess("alchemy plan", plan);
      expect(plan.output).toContain("[Greeter] update");
      expect(plan.output).not.toContain("replace");
      expectSuccess("alchemy deploy", await shop.deploy());
      const view = (await api("GET", `/apps/${name}`)).body;
      expect(view.memoryMb).toBe(changedMemoryMb);
      expect(view.recordRequests).toBe(false);
      expect(view.env ?? {}).toEqual({});
      if (tailscaleEnabled) {
        expect((await tagsOf())[greeter]).toEqual(["tag:web"]);
        expect(await definedTags(greeter, ["tag:web"])).toEqual(["tag:web"]);
      }
      // The App, and so its Prefix, kept its name.
      expect(await keys(name)).not.toBeEmpty();
    },
    DEPLOY_TIMEOUT,
  );

  test(
    "returns the App to organismd's defaults when the settings go",
    async () => {
      shop.write("alchemy.run.ts", source(""));
      expectSuccess("alchemy deploy", await shop.deploy());
      const view = (await api("GET", `/apps/${name}`)).body;
      expect(view.memoryMb ?? undefined).toBeUndefined();
      expect(view.recordRequests).toBe(true);
      if (tailscaleEnabled) {
        expect((await tagsOf())[greeter]).toBeUndefined();
        expect(await definedTags(greeter, DEFAULT_TAGS)).toEqual(DEFAULT_TAGS);
      }
    },
    DEPLOY_TIMEOUT,
  );

  test(
    "sets, changes and removes the storage warning limit without a restart",
    async () => {
      const view = async () => (await api("GET", `/apps/${name}`)).body;
      const deploy = async (props: string) => {
        shop.write("alchemy.run.ts", source(props));
        expectSuccess("alchemy deploy", await shop.deploy());
        return view();
      };
      const before = await deploy("");
      for (const limit of [512, 1024]) {
        const set = await deploy(`organism: { storageWarnAtMb: ${limit} },`);
        expect(set.storageWarnAtMb).toBe(limit);
        expect(set.instances[0].pid).toBe(before.instances[0].pid);
      }
      const removed = await deploy("");
      expect(removed.storageWarnAtMb).toBeUndefined();
      expect(removed.instances[0].pid).toBe(before.instances[0].pid);
    },
    DEPLOY_TIMEOUT,
  );

  test(
    "puts settings changed with organismctl back at the next deploy that changes the App",
    async () => {
      const settings = async () => {
        const { memoryMb, recordRequests, protect, storageWarnAtMb } = (
          await api("GET", `/apps/${name}`)
        ).body;
        return { memoryMb: memoryMb ?? undefined, recordRequests, protect, storageWarnAtMb };
      };
      const declared = { memoryMb, recordRequests: false, protect: true, storageWarnAtMb: 512 };
      shop.write("alchemy.run.ts", source(`organism: ${JSON.stringify(declared)},`));
      expectSuccess("alchemy deploy", await shop.deploy());
      expect(await settings()).toEqual(declared);

      const changed = {
        memoryMb: null,
        recordRequests: true,
        protect: false,
        storageWarnAtMb: null,
      };
      expect((await api("PATCH", `/apps/${name}`, changed)).status).toBe(200);
      const live = await settings();
      expect(live).toEqual({
        memoryMb: undefined,
        recordRequests: true,
        protect: undefined,
        storageWarnAtMb: undefined,
      });
      expectSuccess("unchanged alchemy deploy", await shop.deploy());
      expect(await settings()).toEqual(live);

      shop.write("greeter.js", greeterSource("changed"));
      expectSuccess("changed alchemy deploy", await shop.deploy());
      expect(await settings()).toEqual(declared);

      shop.write("alchemy.run.ts", source(""));
      expectSuccess("alchemy deploy", await shop.deploy());
    },
    DEPLOY_TIMEOUT,
  );

  test(
    "protects the App from a destroy until the setting goes",
    async () => {
      shop.write("alchemy.run.ts", source("organism: { protect: true },"));
      expectSuccess("alchemy deploy", await shop.deploy());
      expect((await api("GET", `/apps/${name}`)).body.protect).toBe(true);
      const rows = async () =>
        (await api("GET", `/state/stacks/OrganismTest/stages/${shop.stage}/resources`)).body;
      const before = await rows();
      expect(before).toContain("Greeter");
      const destroy = await shop.destroy();
      expect(destroy.exitCode).not.toBe(0);
      expect(destroy.output).toContain(`organismctl app update ${name} --protect off`);
      // Every member records the App by now, and none may lose its row: a
      // Worker created again gets another script name, and so other objects.
      expect(await rows()).toEqual(before);
      expect((await api("GET", `/apps/${name}`)).body.deleting).toBe(false);
      shop.write("alchemy.run.ts", source(""));
      expectSuccess("alchemy deploy", await shop.deploy());
      expect((await api("GET", `/apps/${name}`)).body.protect).toBeUndefined();
      expectSuccess("alchemy destroy", await shop.destroy());
      expect((await api("GET", `/apps/${name}`)).status).toBe(404);
    },
    DEPLOY_TIMEOUT,
  );
});

test(
  "a destroy refused after a first deploy still names the App once protection is off",
  async () => {
    const source = (roots: string[]) => `
import * as Alchemy from "alchemy";
import * as Cloudflare from "@alchemy.run/cloudflare";
import * as Effect from "effect/Effect";
import * as Organism from ${JSON.stringify(ORGANISM)};

export default Alchemy.Stack(
  "OrganismTest",
  { providers: Organism.providers(), state: Organism.state() },
  Effect.gen(function* () {
    const greeter = yield* Cloudflare.Worker("Greeter", {
      main: "./greeter.js",
      compatibility: { date: "2026-09-01" },
      organism: { protect: true },
    });
    for (const id of ${JSON.stringify(roots)}) {
      yield* Cloudflare.Worker(id, {
        main: "./api.js",
        compatibility: { date: "2026-09-01" },
        env: { GREETER: greeter },
      });
    }
  }),
);
`;
    const shop = stack({
      "alchemy.run.ts": source(["Api", "Web"]),
      "api.js": API,
      "greeter.js": greeterSource("hello"),
    });
    try {
      expectSuccess("alchemy deploy", await shop.deploy());
      const name = (await attributes(shop.stage, "Api")).organism.app;
      // Removing a Worker deletes no App, so protection doesn't stop it.
      shop.write("alchemy.run.ts", source(["Api"]));
      expectSuccess("alchemy deploy", await shop.deploy());
      const refused = await shop.destroy();
      expect(refused.exitCode).not.toBe(0);
      expect(refused.output).toContain(`organismctl app update ${name} --protect off`);
      expect((await api("PATCH", `/apps/${name}`, { protect: false })).status).toBe(200);
      expectSuccess("alchemy destroy", await shop.destroy());
      expect((await api("GET", `/apps/${name}`)).status).toBe(404);
    } finally {
      await shop.dispose();
    }
  },
  DEPLOY_TIMEOUT,
);

test(
  "a failed first deploy of a protected App leaves no App behind",
  async () => {
    const shop = stack({
      "alchemy.run.ts": stackSource({ workerProps: "organism: { protect: true }," }),
      "worker.ts": `throw new Error("broken on purpose");\nexport default {};\n`,
    });
    const apps = async () => (await api("GET", "/status")).body.apps.map((app: any) => app.name);
    try {
      const before = await apps();
      expect((await shop.deploy()).exitCode).not.toBe(0);
      expect(await apps()).toEqual(before);
    } finally {
      await shop.dispose();
    }
  },
  DEPLOY_TIMEOUT,
);
