import { expect, test } from "bun:test";
import * as Effect from "effect/Effect";
import { buildWorker, compatibility } from "../../alchemy/src/build.ts";

test("the live Worker and Durable Object bundle into one celld-compatible module", async () => {
  const built = await Effect.runPromise(
    buildWorker({
      fqn: "ConsoleLiveBuildTest",
      script: "console-live",
      main: new URL("./worker.ts", import.meta.url).href,
      external: false,
      durableObjects: ["ConsoleLive"],
      wrap: true,
      compatibility: compatibility({ date: "2026-09-01" }, false),
      crons: [],
      scheduled: false,
      stack: { name: "ConsoleTest", stage: "unit" },
      output: undefined,
    }),
  );
  const module = built.artifact.module!;
  expect(module.name).toBe("entry.js");
  expect(module.content).toContain("ConsoleLive");
  expect(module.content).toContain("/api/live");
  expect(module.content).toContain("before this isolate fetched its secrets");
  // celld rejects this Node API during module initialization. Deploy-time
  // credential/profile resolution must not pull build tooling into the Worker.
  expect(module.content).not.toContain("createRequire");
  expect(module.content).not.toContain("Organism: set ORGANISM_URL");
}, 60_000);
