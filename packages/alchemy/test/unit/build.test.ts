import { describe, expect, test } from "bun:test";
import path from "node:path";
import * as Effect from "effect/Effect";
import * as Exit from "effect/Exit";
import { type BuildInput, buildWorker, compatibility, plannedModuleName } from "../../src/build.ts";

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
