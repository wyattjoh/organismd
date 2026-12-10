import { describe, expect, test } from "bun:test";
import { mkdtempSync, readdirSync, readFileSync, rmSync, writeFileSync } from "node:fs";
import { tmpdir } from "node:os";
import path from "node:path";
import * as Effect from "effect/Effect";
import * as Exit from "effect/Exit";
import {
  assetOnlyDeploy,
  type BuildInput,
  buildWorker,
  compatibility,
  plannedBuild,
  plannedModuleName,
  sourceInputHash,
  withConfig,
  withSource,
} from "../../src/build.ts";
import {
  type BindingRow,
  bindingAliases,
  bindingConfig,
  workflowClasses,
} from "../../src/bindings.ts";
import { envConfig, needsWrapper } from "../../src/env.ts";

const fixture = (file: string) => path.join(import.meta.dirname, "fixtures", file);

const input = (overrides: Partial<BuildInput>): BuildInput => ({
  fqn: "Api",
  script: "shop-api",
  main: fixture("plain-worker.ts"),
  external: true,
  durableObjects: [],
  wrap: false,
  compatibility: compatibility({ date: "2026-09-01" }, true),
  crons: [],
  scheduled: false,
  stack: { name: "Test", stage: "unit" },
  output: undefined,
  ...overrides,
});

/**
 * Runs a built ordinary Worker's module in a fresh Bun process whose console
 * records each call as celld's would see it, then fetches it once.
 */
const consoleCalls = async (module: string): Promise<unknown[][]> => {
  const dir = mkdtempSync(path.join(tmpdir(), "organism-console-"));
  try {
    writeFileSync(path.join(dir, "entry.mjs"), module);
    writeFileSync(
      path.join(dir, "run.mjs"),
      [
        "const calls = [];",
        "const record = (level) => (...args) => { calls.push([level, ...args]); };",
        'globalThis.console = Object.fromEntries(["debug", "error", "info", "log", "warn"].map((level) => [level, record(level)]));',
        'const worker = (await import("./entry.mjs")).default;',
        'await worker.fetch(new Request("http://worker/"), {}, {});',
        "process.stdout.write(JSON.stringify(calls));",
      ].join("\n"),
    );
    const child = Bun.spawn(["bun", path.join(dir, "run.mjs")], { stdout: "pipe", stderr: "pipe" });
    const [stdout, stderr, code] = await Promise.all([
      new Response(child.stdout).text(),
      new Response(child.stderr).text(),
      child.exited,
    ]);
    if (code !== 0) {
      throw new Error(`the built Worker failed (${code}): ${stderr}`);
    }
    return JSON.parse(stdout);
  } finally {
    rmSync(dir, { recursive: true, force: true });
  }
};

/**
 * Imports a built ordinary Worker's module in a fresh Bun process and
 * describes its export `name`: its class name, and what calling `method` on
 * an instance returns.
 */
const exportedClass = async (module: string, name: string, method: string) => {
  const dir = mkdtempSync(path.join(tmpdir(), "organism-export-"));
  try {
    writeFileSync(path.join(dir, "entry.mjs"), module);
    writeFileSync(
      path.join(dir, "run.mjs"),
      [
        'const Class = (await import("./entry.mjs"))[process.argv[2]];',
        "const instance = new Class({}, {});",
        "const returned = await instance[process.argv[3]]();",
        "process.stdout.write(JSON.stringify({ name: Class.name, returned }));",
      ].join("\n"),
    );
    const child = Bun.spawn(["bun", path.join(dir, "run.mjs"), name, method], {
      stdout: "pipe",
      stderr: "pipe",
    });
    const [stdout, stderr, code] = await Promise.all([
      new Response(child.stdout).text(),
      new Response(child.stderr).text(),
      child.exited,
    ]);
    if (code !== 0) {
      throw new Error(`the built Worker failed (${code}): ${stderr}`);
    }
    return JSON.parse(stdout);
  } finally {
    rmSync(dir, { recursive: true, force: true });
  }
};

/**
 * Runs a built ordinary Worker's module in a fresh Bun process under celld's
 * `raw` env (`cloudflare:workers` stubbed with it as the importable
 * `env`), and returns what it reports: the default export's `fetch`
 * response, and what each `[class, method]` of `calls` returns on a new
 * instance of that class.
 */
const runWithEnv = async (
  module: string,
  raw: Record<string, unknown>,
  calls: [string, string][],
) => {
  const dir = mkdtempSync(path.join(tmpdir(), "organism-env-"));
  try {
    writeFileSync(path.join(dir, "entry.mjs"), module);
    writeFileSync(
      path.join(dir, "run.mjs"),
      [
        "const raw = JSON.parse(process.argv[2]);",
        "Bun.plugin({",
        "  setup(build) {",
        '    build.module("cloudflare:workers", () => ({',
        '      loader: "object",',
        "      exports: {",
        "        env: raw,",
        "        WorkflowEntrypoint: class { constructor(ctx, env) { this.ctx = ctx; this.env = env; } },",
        "        WorkerEntrypoint: class { constructor(ctx, env) { this.ctx = ctx; this.env = env; } },",
        "      },",
        "    }));",
        "  },",
        "});",
        'const entry = await import("./entry.mjs");',
        'const response = await entry.default.fetch(new Request("http://worker/"), raw, {});',
        "const result = { fetch: await response.json() };",
        "for (const [name, method] of JSON.parse(process.argv[3])) {",
        "  result[name] = await new entry[name]({}, raw)[method]();",
        "}",
        "process.stdout.write(JSON.stringify(result));",
      ].join("\n"),
    );
    const child = Bun.spawn(
      ["bun", path.join(dir, "run.mjs"), JSON.stringify(raw), JSON.stringify(calls)],
      { stdout: "pipe", stderr: "pipe" },
    );
    const [stdout, stderr, code] = await Promise.all([
      new Response(child.stdout).text(),
      new Response(child.stderr).text(),
      child.exited,
    ]);
    if (code !== 0) {
      throw new Error(`the built Worker failed (${code}): ${stderr}`);
    }
    return JSON.parse(stdout);
  } finally {
    rmSync(dir, { recursive: true, force: true });
  }
};

/**
 * The minified module's call tagging its console as `shop-api` (strings
 * quoted with backticks).
 */
const TAG_CALL = /tagConsole\(globalThis\.console,\s*["`]shop-api["`]\)/;

// Building an Effect-native Worker bundles effect and alchemy's runtime.
const BUILD_TIMEOUT = 60_000;
// A Vite build runs Vite in a child process for the client and the server.
const VITE_TIMEOUT = 120_000;

describe("buildWorker", () => {
  test(
    "builds an ordinary Worker into one module with dynamic imports inlined",
    async () => {
      const built = await Effect.runPromise(buildWorker(input({ fqn: "Plain" })));
      expect(built.artifact.module!.name).toBe("entry.js");
      expect(built.artifact.module!.content).toContain("from a lazily imported module");
      expect(built.artifact.wasm).toEqual([]);
      expect(built.artifact.config).toEqual({
        compatibility_date: "2026-09-01",
        compatibility_flags: [],
      });
    },
    BUILD_TIMEOUT,
  );

  test(
    "drops a Node built-in imported only for its side effects, which celld may not stub",
    async () => {
      const built = await Effect.runPromise(
        buildWorker(input({ fqn: "NodeImports", main: fixture("node-import-worker.ts") })),
      );
      expect(built.artifact.module!.content).not.toContain("node:string_decoder");
      expect(built.artifact.module!.content).toContain("node:crypto");
    },
    BUILD_TIMEOUT,
  );

  test(
    "names the module as a plan predicts, by its file name alone",
    async () => {
      for (const entryFileNames of ["library/worker.js", "[name].mjs", "out/[name].js"]) {
        const output = { entryFileNames };
        const built = await Effect.runPromise(
          buildWorker(input({ fqn: `Named-${entryFileNames.replace(/\W/g, "_")}`, output })),
        );
        expect(built.artifact.module!.name).toBe(plannedModuleName(output)!);
      }
      expect(plannedModuleName({ entryFileNames: "library/worker.js" })).toBe("worker.js");
      expect(plannedModuleName({ entryFileNames: "[name]-[hash].js" })).toBeUndefined();
    },
    BUILD_TIMEOUT,
  );

  test(
    "builds an Effect-native Worker into one module",
    async () => {
      const built = await Effect.runPromise(
        buildWorker(
          input({
            fqn: "Effect",
            main: fixture("effect-worker.ts"),
            external: false,
            compatibility: compatibility({ date: "2026-09-01" }, false),
          }),
        ),
      );
      expect(built.artifact.module!.name).toBe("entry.js");
      expect(built.artifact.module!.content).toContain("from a lazily imported module");
    },
    BUILD_TIMEOUT,
  );

  test(
    "takes no helper the entry chunk exports for an orphan chunk as a Durable Object class or an export",
    async () => {
      // Its Queue consumer pulls in `@distilled.cloud/s3`, whose lazily
      // imported module rolldown emits as a chunk nothing imports, so the
      // entry chunk also exports mangled helpers.
      const built = await Effect.runPromise(
        buildWorker(
          input({
            fqn: "Queue",
            main: path.join(import.meta.dirname, "..", "stack", "fixtures", "queue-worker.ts"),
            external: false,
            compatibility: compatibility({ date: "2026-09-01" }, false),
          }),
        ),
      );
      expect(built.artifact.module!.content).not.toContain("extends notThenable(");
      // celld refuses a module export that isn't a handler or a class.
      const exported = [...built.artifact.module!.content.matchAll(/export\s*\{([^}]*)\}/g)]
        .flatMap((match) => match[1]!.split(","))
        .map((item) =>
          item
            .trim()
            .split(/\s+as\s*/)
            .at(-1),
        );
      expect(exported).toEqual(["default"]);
    },
    BUILD_TIMEOUT,
  );

  test(
    "builds the profile-configured console without bundling deploy-time credentials",
    async () => {
      const built = await Effect.runPromise(
        buildWorker(
          input({
            fqn: "Console",
            main: path.resolve(import.meta.dirname, "../../../console/src/worker.ts"),
            external: false,
            wrap: true,
            compatibility: compatibility({ date: "2026-09-01" }, false),
          }),
        ),
      );
      expect(built.artifact.module!.content).toContain("Console live connection failed");
      expect(built.artifact.module!.content).not.toContain("createRequire");
      expect(built.artifact.module!.content).not.toContain("Organism: set ORGANISM_URL");
    },
    BUILD_TIMEOUT,
  );

  for (const [kind, main, external] of [
    ["an ordinary", "plain-worker.ts", true],
    ["an Effect-native", "effect-worker.ts", false],
  ] as const) {
    test(
      `wraps ${kind} Worker in the Entry wrapper, still as one module`,
      async () => {
        const built = await Effect.runPromise(
          buildWorker(
            input({
              fqn: `Wrapped${external}`,
              main: fixture(main),
              external,
              wrap: true,
              compatibility: compatibility({ date: "2026-09-01" }, external),
            }),
          ),
        );
        expect(built.artifact.module!.content).toContain("before this isolate fetched its secrets");
        expect(built.artifact.module!.content).toContain("from a lazily imported module");
      },
      BUILD_TIMEOUT,
    );
  }

  test(
    "fails when the output splits into chunks",
    async () => {
      const exit = await Effect.runPromiseExit(
        buildWorker(input({ fqn: "Split", output: { codeSplitting: true } })),
      );
      expect(Exit.isFailure(exit)).toBe(true);
      expect(String(exit)).toContain("JavaScript chunks");
    },
    BUILD_TIMEOUT,
  );

  test("folds crons into celld's triggers", async () => {
    const built = await Effect.runPromise(
      buildWorker(input({ fqn: "Crons", crons: ["*/5 * * * *"] })),
    );
    expect(built.artifact.config.triggers).toEqual({ crons: ["*/5 * * * *"] });
  });

  for (const [kind, main, external] of [
    ["an ordinary", "plain-worker.ts", true],
    ["an Effect-native", "effect-worker.ts", false],
  ] as const) {
    test(
      `gives ${kind} Worker whose router fires its crons the scheduled entrypoint and no triggers`,
      async () => {
        const built = await Effect.runPromise(
          buildWorker(
            input({
              fqn: `Scheduled${external}`,
              main: fixture(main),
              external,
              crons: ["* * * * *"],
              scheduled: true,
              compatibility: compatibility({ date: "2026-09-01" }, external),
            }),
          ),
        );
        expect(built.artifact.config.triggers).toBeUndefined();
        expect(built.artifact.module!.content).toContain("__OrganismScheduled");
        expect(built.artifact.module!.content).toMatch(TAG_CALL);
        expect(built.artifact.module!.content).toContain("from a lazily imported module");
      },
      BUILD_TIMEOUT,
    );
  }

  test("refuses an ordinary Worker exporting the scheduled entrypoint's name", async () => {
    const exit = await Effect.runPromiseExit(
      buildWorker(input({ fqn: "Reserved", main: fixture("reserved-export-worker.ts") })),
    );
    expect(Exit.isFailure(exit)).toBe(true);
    expect(String(exit)).toContain(
      "Worker Reserved exports __OrganismScheduled, a name organism reserves",
    );
  });

  test("refuses an ordinary Worker re-exporting the scheduled entrypoint's name", async () => {
    const exit = await Effect.runPromiseExit(
      buildWorker(input({ fqn: "Reexported", main: fixture("reserved-reexport-worker.ts") })),
    );
    expect(Exit.isFailure(exit)).toBe(true);
    expect(String(exit)).toContain(
      "Worker Reexported exports __OrganismScheduled, a name organism reserves",
    );
  });

  test(
    "names the chunk a split output would deploy",
    async () => {
      const exit = await Effect.runPromiseExit(
        buildWorker(input({ fqn: "SplitNamed", output: { codeSplitting: true } })),
      );
      expect(Exit.isFailure(exit)).toBe(true);
      expect(String(exit)).toMatch(/lazy[^,)]*\.js/);
    },
    BUILD_TIMEOUT,
  );

  test(
    "takes an Effect-native Worker's Durable Object classes and SQL migrations from Alchemy's entry",
    async () => {
      const built = await Effect.runPromise(
        buildWorker(
          input({
            fqn: "EffectExports",
            main: fixture("effect-worker.ts"),
            external: false,
            compatibility: compatibility({ date: "2026-09-01" }, false),
            exports: {
              Counter: { kind: "durableObject", constructor: Effect.void } as any,
              "alchemy:sql-migrations:unit": {
                kind: "sqlMigrations",
                snapshot: {
                  _tag: "Cloudflare.SqlMigrations",
                  table: "organism_unit_migrations",
                  records: [],
                },
              } as any,
            },
          }),
        ),
      );
      const module = built.artifact.module!.content;
      expect(module).toContain("organism_unit_migrations");
      expect(module).toMatch(/export\s*\{[^}]*\bCounter\b/);
    },
    BUILD_TIMEOUT,
  );

  for (const wrap of [false, true]) {
    test(
      `exports an ordinary Worker's dotted Durable Object class by its dotted name ${wrap ? "with" : "without"} the env wrapper`,
      async () => {
        const built = await Effect.runPromise(
          buildWorker(
            input({
              fqn: `Dotted${wrap}`,
              main: fixture("dotted-worker.ts"),
              durableObjects: ["Model.View"],
              wrap,
            }),
          ),
        );
        expect(
          await exportedClass(built.artifact.module!.content, "Model.View", "version"),
        ).toEqual({ name: wrap ? "Model.View" : "View", returned: "v1" });
      },
      BUILD_TIMEOUT,
    );
  }

  for (const wrap of [false, true]) {
    test(
      `exports an Effect-native Worker's dotted Durable Object class by its dotted name ${wrap ? "with" : "without"} the env wrapper`,
      async () => {
        const built = await Effect.runPromise(
          buildWorker(
            input({
              fqn: `EffectDotted${wrap}`,
              main: fixture("effect-worker.ts"),
              external: false,
              wrap,
              compatibility: compatibility({ date: "2026-09-01" }, false),
              exports: {
                "Model.View": { kind: "durableObject", constructor: Effect.void } as any,
              },
            }),
          ),
        );
        expect(built.artifact.module!.content).toMatch(/\bas\s*["'`]Model\.View["'`]/);
      },
      BUILD_TIMEOUT,
    );
  }

  test(
    "exports an Effect-native Worker's dotted Workflow class by its dotted name",
    async () => {
      const built = await Effect.runPromise(
        buildWorker(
          input({
            fqn: "EffectDottedWorkflow",
            main: fixture("effect-worker.ts"),
            external: false,
            wrap: true,
            compatibility: compatibility({ date: "2026-09-01" }, false),
            exports: {
              "Model.DomainBackfill": { kind: "workflow", make: () => undefined } as any,
            },
          }),
        ),
      );
      expect(built.artifact.module!.content).toMatch(/\bas\s*["'`]Model\.DomainBackfill["'`]/);
    },
    BUILD_TIMEOUT,
  );

  test(
    "answers a dotted Workflow binding deployed under an alias in every env, hiding organism's own keys",
    async () => {
      const rows: BindingRow[] = [
        {
          sid: "Backfill",
          data: {
            bindings: [
              {
                type: "workflow",
                name: "Model.DomainBackfill",
                workflowName: "shop-api-model-domainbackfill-1234abcd",
                className: "Model.DomainBackfill",
              },
            ],
          },
        },
      ];
      const aliases = bindingAliases(rows);
      const env = { plain: { GREETING: "hi" }, json: {}, secrets: {} };
      const [workflow] = bindingConfig(rows, "shop-api").workflows as { binding: string }[];
      // celld's env: the plain vars, and the Workflow under its deployed name.
      const raw = {
        ...(envConfig(env, aliases).vars as Record<string, string>),
        [workflow!.binding]: { id: "backfill" },
      };
      const built = await Effect.runPromise(
        buildWorker(
          input({
            fqn: "Aliased",
            main: fixture("aliased-worker.js"),
            durableObjects: ["Counter", ...workflowClasses(rows)],
            workflows: workflowClasses(rows),
            wrap: needsWrapper(env, aliases),
          }),
        ),
      );
      const seen = { id: "backfill", has: true, keys: ["GREETING", "Model.DomainBackfill"] };
      expect(
        await runWithEnv(built.artifact.module!.content, raw, [
          ["Counter", "seen"],
          ["Model.DomainBackfill", "run"],
        ]),
      ).toEqual({
        fetch: { handler: seen, imported: seen },
        Counter: seen,
        "Model.DomainBackfill": seen,
      });
    },
    BUILD_TIMEOUT,
  );

  test(
    "builds a Vite Website's server output into one module beside its client assets",
    async () => {
      const built = await Effect.runPromise(
        buildWorker(
          input({
            fqn: "Site",
            main: undefined,
            vite: { rootDir: fixture("vite-site"), main: "./src/worker.ts" },
            env: { VITE_GREETING: "inlined at build time", GREETING: "server only" },
          }),
        ),
      );
      expect(built.artifact.module!.content).toContain("from a lazily imported module");
      expect(built.artifact.module!.content).not.toContain("import(");
      expect(built.artifact.module!.content).toMatch(TAG_CALL);
      const client = readdirSync(path.join(built.assets!, "assets"));
      const script = client.find((file) => file.endsWith(".js"))!;
      const code = readFileSync(path.join(built.assets!, "assets", script), "utf8");
      expect(code).toContain("inlined at build time");
      expect(code).not.toContain("server only");
    },
    VITE_TIMEOUT,
  );

  test(
    "knows a Vite Website's digest from its source's input digest without building",
    async () => {
      const site = input({
        fqn: "PlannedSite",
        main: undefined,
        vite: { rootDir: fixture("vite-site"), main: "./src/worker.ts" },
      });
      const built = withSource(await Effect.runPromise(buildWorker(site)), "input-a");
      expect(withSource(plannedBuild(site), "input-a").digest).toBe(built.digest);
      expect(withSource(plannedBuild(site), "input-b").digest).not.toBe(built.digest);
      expect(await Effect.runPromise(sourceInputHash(site))).toBe(
        await Effect.runPromise(sourceInputHash(site)),
      );
      expect(await Effect.runPromise(sourceInputHash(input({})))).toBeUndefined();
    },
    VITE_TIMEOUT,
  );

  test(
    "builds a Vite SPA with no server output into an asset-only Worker",
    async () => {
      const built = await Effect.runPromise(
        buildWorker(
          input({
            fqn: "Spa",
            main: undefined,
            vite: { rootDir: fixture("vite-spa") },
            env: { VITE_GREETING: "inlined at build time" },
          }),
        ),
      );
      expect(built.artifact.module).toBeUndefined();
      expect(built.artifact.wasm).toEqual([]);
      expect(readdirSync(built.assets!)).toContain("index.html");
    },
    VITE_TIMEOUT,
  );

  test(
    "gives an asset-only Worker in a routed App an entry serving its assets",
    async () => {
      const built = await Effect.runPromise(
        buildWorker(
          input({
            fqn: "RoutedSpa",
            main: undefined,
            vite: { rootDir: fixture("vite-spa") },
            assetsFirst: true,
          }),
        ),
      );
      expect(built.artifact.module?.content).toContain("env.ASSETS.fetch(request)");
      expect(built.artifact.module?.content).not.toContain("import");
    },
    VITE_TIMEOUT,
  );

  test("builds a Worker with neither main nor vite into an asset-only Worker", async () => {
    const built = await Effect.runPromise(buildWorker(input({ fqn: "Static", main: undefined })));
    expect(built.artifact.module).toBeUndefined();
  });

  test(
    "refuses `run_worker_first` on a Vite SPA, which runs no code",
    async () => {
      const exit = await Effect.runPromiseExit(
        buildWorker(
          input({
            fqn: "SpaFirst",
            main: undefined,
            vite: { rootDir: fixture("vite-spa") },
            runWorkerFirst: true,
          }),
        ),
      );
      expect(String(exit)).toContain(
        "Worker SpaFirst serves only static assets, so `assets.runWorkerFirst` has no code to run first",
      );
    },
    VITE_TIMEOUT,
  );

  test("deploys an asset-only Worker without its vars, keeping the digest a plan compares", async () => {
    const built = withConfig(await Effect.runPromise(buildWorker(input({ main: undefined }))), {
      vars: { VITE_GREETING: "inlined at build time" },
    });
    const deployed = await Effect.runPromise(assetOnlyDeploy("Static", built));
    expect(deployed.artifact.config.vars).toBeUndefined();
    expect(deployed.digest).toBe(built.digest);

    const bound = withConfig(built, { kv_namespaces: [{ binding: "CACHE", id: "cache" }] });
    expect(String(await Effect.runPromiseExit(assetOnlyDeploy("Static", bound)))).toContain(
      "Worker Static serves only static assets, so it takes no bindings (kv_namespaces)",
    );

    const coded = await Effect.runPromise(buildWorker(input({ fqn: "Coded" })));
    expect(await Effect.runPromise(assetOnlyDeploy("Coded", coded))).toBe(coded);
  });

  test("refuses crons on an asset-only Worker, which runs no code", async () => {
    const exit = await Effect.runPromiseExit(
      buildWorker(input({ fqn: "StaticCrons", main: undefined, crons: ["* * * * *"] })),
    );
    expect(String(exit)).toContain("Worker StaticCrons serves only static assets");
  });

  test(
    "builds an Astro Website's server output into one module beside its client assets",
    async () => {
      const site = input({
        fqn: "AstroSite",
        main: undefined,
        source: {
          provider: "@alchemy.run/frontend-frameworks/astro/source",
          devMode: "server",
          rootDir: fixture("astro-site"),
          options: { astro: { output: "server" } },
        },
      });
      const built = await Effect.runPromise(buildWorker(site));
      expect(built.artifact.module!.content).toContain("from a lazily imported module");
      // Astro's island runtime, inlined as text for the client, keeps its own
      // `import(url)`; no import of another server file remains.
      expect(built.artifact.module!.content).not.toMatch(/\bimport\(\s*["'`]\.\.?\//);
      expect(built.artifact.module!.content).toMatch(TAG_CALL);
      expect(readFileSync(path.join(built.assets!, "hello.txt"), "utf8")).toBe("a static file\n");
      expect(await Effect.runPromise(sourceInputHash(site))).toBe(
        await Effect.runPromise(sourceInputHash(site)),
      );
    },
    VITE_TIMEOUT,
  );

  test(
    "builds an Effect UI Website's server handler into one module beside its prerendered pages",
    async () => {
      const site = input({
        fqn: "EffectUISite",
        main: undefined,
        source: {
          provider: "@alchemy.run/frontend-frameworks/effect-ui/source",
          devMode: "server",
          rootDir: fixture("effect-ui-site"),
          options: {},
        },
      });
      const built = await Effect.runPromise(buildWorker(site));
      // HtmlServerVite's handler, with the page title its App renders.
      expect(built.artifact.module!.content).toContain("Effect UI Fixture: ");
      expect(built.artifact.module!.content).not.toMatch(/\bimport\(\s*["'`]\.\.?\//);
      expect(built.artifact.module!.content).toMatch(TAG_CALL);
      expect(readFileSync(path.join(built.assets!, "effect-ui-probe.txt"), "utf8")).toBe(
        "EFFECT_UI_STATIC_ASSET",
      );
      // The prerendered home page is an asset, rendered with its state.
      expect(readFileSync(path.join(built.assets!, "index.html"), "utf8")).toContain('id="state"');
    },
    VITE_TIMEOUT,
  );

  for (const wrap of [false, true]) {
    test(
      `tags the console output of an ordinary Worker ${wrap ? "with" : "without"} the env wrapper, from module scope on`,
      async () => {
        const built = await Effect.runPromise(
          buildWorker(input({ fqn: `Console${wrap}`, main: fixture("console-worker.ts"), wrap })),
        );
        expect(await consoleCalls(built.artifact.module!.content)).toEqual([
          ["log", "[organism:shop-api] module evaluated"],
          ["error", "[organism:shop-api] request failed"],
          ["error", "[organism:shop-api] at line two"],
          ["warn", "[organism:shop-api] slow"],
        ]);
      },
      BUILD_TIMEOUT,
    );
  }

  test(
    "tags the console output of a routed Worker serving its assets first",
    async () => {
      const built = await Effect.runPromise(
        buildWorker(
          input({
            fqn: "ConsoleAssetsFirst",
            main: fixture("console-worker.ts"),
            assetsFirst: true,
          }),
        ),
      );
      expect(await consoleCalls(built.artifact.module!.content)).toEqual([
        ["log", "[organism:shop-api] module evaluated"],
        ["error", "[organism:shop-api] request failed"],
        ["error", "[organism:shop-api] at line two"],
        ["warn", "[organism:shop-api] slow"],
      ]);
    },
    BUILD_TIMEOUT,
  );

  test("refuses a script name celld wouldn't accept, which the tag carries", async () => {
    for (const script of ["Shop", "shop api", "shop]", "-shop", ""]) {
      const exit = await Effect.runPromiseExit(buildWorker(input({ fqn: "BadScript", script })));
      expect(Exit.isFailure(exit)).toBe(true);
      expect(String(exit)).toContain(
        `Worker BadScript has the script name ${JSON.stringify(script)}`,
      );
    }
  });

  test(
    "tags an Effect-native Worker's console before the stdin shim and its own modules run",
    async () => {
      const built = await Effect.runPromise(
        buildWorker(
          input({
            fqn: "EffectConsole",
            main: fixture("effect-worker.ts"),
            external: false,
            compatibility: compatibility({ date: "2026-09-01" }, false),
          }),
        ),
      );
      const module = built.artifact.module!.content;
      const tagged = module.search(TAG_CALL);
      expect(tagged).toBeGreaterThan(-1);
      expect(tagged).toBeLessThan(module.indexOf("globalThis.process?.stdin"));
      expect(tagged).toBeLessThan(module.indexOf("from a lazily imported module"));
    },
    BUILD_TIMEOUT,
  );

  test("the digest follows the content", async () => {
    const a = await Effect.runPromise(buildWorker(input({ fqn: "A" })));
    const b = await Effect.runPromise(buildWorker(input({ fqn: "B" })));
    const c = await Effect.runPromise(buildWorker(input({ fqn: "C", crons: ["0 * * * *"] })));
    expect(a.digest).toBe(b.digest);
    expect(c.digest).not.toBe(a.digest);
    const renamed = await Effect.runPromise(buildWorker(input({ fqn: "D", script: "other" })));
    expect(renamed.digest).not.toBe(a.digest);
  });
});

describe("compatibility", () => {
  test("defaults the date and adds nodejs_compat only before it is default-on", () => {
    expect(compatibility(undefined, true)).toEqual({ date: "2026-08-31", flags: [] });
    expect(compatibility({ date: "2025-01-01" }, true)).toEqual({
      date: "2025-01-01",
      flags: ["nodejs_compat"],
    });
    expect(compatibility({ date: "2024-01-01" }, true).flags).toEqual([]);
    expect(compatibility({ date: "2024-01-01" }, false).flags).toEqual(["nodejs_compat"]);
    expect(compatibility({ date: "2025-01-01", flags: ["no_nodejs_compat"] }, true).flags).toEqual([
      "no_nodejs_compat",
    ]);
  });
});
