import { describe, expect, test } from "bun:test";
import { readdirSync, readFileSync } from "node:fs";
import path from "node:path";
import * as Effect from "effect/Effect";
import * as Exit from "effect/Exit";
import {
  type BuildInput,
  buildWorker,
  compatibility,
  plannedBuild,
  plannedModuleName,
  sourceInputHash,
  withSource,
} from "../../src/build.ts";

const fixture = (file: string) => path.join(import.meta.dirname, "fixtures", file);

const input = (overrides: Partial<BuildInput>): BuildInput => ({
  fqn: "Api",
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

// Building an Effect-native Worker bundles effect and alchemy's runtime.
const BUILD_TIMEOUT = 60_000;
// A Vite build runs Vite in a child process for the client and the server.
const VITE_TIMEOUT = 120_000;

describe("buildWorker", () => {
  test(
    "builds an ordinary Worker into one module with dynamic imports inlined",
    async () => {
      const built = await Effect.runPromise(buildWorker(input({ fqn: "Plain" })));
      expect(built.artifact.module.name).toBe("entry.js");
      expect(built.artifact.module.content).toContain("from a lazily imported module");
      expect(built.artifact.wasm).toEqual([]);
      expect(built.artifact.config).toEqual({
        compatibility_date: "2026-09-01",
        compatibility_flags: [],
      });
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
        expect(built.artifact.module.name).toBe(plannedModuleName(output)!);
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
      expect(built.artifact.module.name).toBe("entry.js");
      expect(built.artifact.module.content).toContain("from a lazily imported module");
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
      expect(built.artifact.module.content).toContain("Console live connection failed");
      expect(built.artifact.module.content).not.toContain("createRequire");
      expect(built.artifact.module.content).not.toContain("Organism: set ORGANISM_URL");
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
        expect(built.artifact.module.content).toContain("before this isolate fetched its secrets");
        expect(built.artifact.module.content).toContain("from a lazily imported module");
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
        expect(built.artifact.module.content).toContain("__OrganismScheduled");
        expect(built.artifact.module.content).toContain("from a lazily imported module");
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
      const module = built.artifact.module.content;
      expect(module).toContain("organism_unit_migrations");
      expect(module).toMatch(/export\s*\{[^}]*\bCounter\b/);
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
      expect(built.artifact.module.content).toContain("from a lazily imported module");
      expect(built.artifact.module.content).not.toContain("import(");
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
    "builds an Astro Website's server output into one module beside its client assets",
    async () => {
      const site = input({
        fqn: "AstroSite",
        main: undefined,
        source: {
          provider: "@alchemy.run/frontend-frameworks/astro/source",
          devMode: "server",
          options: { rootDir: fixture("astro-site"), astro: { output: "server" } },
        },
      });
      const built = await Effect.runPromise(buildWorker(site));
      expect(built.artifact.module.content).toContain("from a lazily imported module");
      // Astro's island runtime, inlined as text for the client, keeps its own
      // `import(url)`; no import of another server file remains.
      expect(built.artifact.module.content).not.toMatch(/\bimport\(\s*["'`]\.\.?\//);
      expect(readFileSync(path.join(built.assets!, "hello.txt"), "utf8")).toBe("a static file\n");
      expect(await Effect.runPromise(sourceInputHash(site))).toBe(
        await Effect.runPromise(sourceInputHash(site)),
      );
    },
    VITE_TIMEOUT,
  );

  test("the digest follows the content", async () => {
    const a = await Effect.runPromise(buildWorker(input({ fqn: "A" })));
    const b = await Effect.runPromise(buildWorker(input({ fqn: "B" })));
    const c = await Effect.runPromise(buildWorker(input({ fqn: "C", crons: ["0 * * * *"] })));
    expect(a.digest).toBe(b.digest);
    expect(c.digest).not.toBe(a.digest);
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
