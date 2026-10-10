import { expect, test } from "bun:test";
import * as Effect from "effect/Effect";
import { buildWorker, compatibility } from "../../alchemy/src/build.ts";

test("the live Worker and Durable Object bundle into one celld-compatible module", async () => {
  const built = await Effect.runPromise(
    buildWorker({
      fqn: "ConsoleLiveBuildTest",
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
  expect(built.artifact.module.name).toBe("entry.js");
  expect(built.artifact.module.content).toContain("ConsoleLive");
  expect(built.artifact.module.content).toContain("/api/live");
  expect(built.artifact.module.content).toContain("before this isolate fetched its secrets");
  // celld rejects this Node API during module initialization. Deploy-time
  // credential/profile resolution must not pull build tooling into the Worker.
  expect(built.artifact.module.content).not.toContain("createRequire");
  expect(built.artifact.module.content).not.toContain("Organism: set ORGANISM_URL");
}, 60_000);
