import { expect } from "bun:test";
import { Stage } from "alchemy/Stage";
import * as Test from "alchemy/Test/Bun";
import * as Effect from "effect/Effect";
import * as Organism from "@wyattjoh/organism-alchemy";
import ConsoleStack from "../alchemy.run.ts";

// Compiles the console's stack in local mode, so no Organism is needed. The
// console Worker's props still resolve Organism credentials, so give it a
// placeholder pair when the environment has none; nothing is contacted.
if (process.env.ORGANISM_URL === undefined && process.env.ORGANISM_API_TOKEN === undefined) {
  process.env.ORGANISM_URL = "http://127.0.0.1:1";
  process.env.ORGANISM_API_TOKEN = "unused";
}
const { test } = Test.make({ providers: Organism.providers(), dev: true, sidecar: false });

test(
  "the console is its Worker, named console, serving a private Vite SPA",
  Effect.gen(function* () {
    const stack = yield* ConsoleStack.pipe(Effect.provideService(Stage, "unit"));
    const resources = Object.values(stack.resources);
    expect(resources.map((resource) => resource.Type)).not.toContain("Organism.App");
    const worker = resources.find((resource) => resource.LogicalId === "Console");
    const site = resources.find((resource) => resource.LogicalId === "ConsoleSite");
    expect(worker?.Props).toHaveProperty("name", "console");
    expect(worker?.Props).not.toHaveProperty("domain");
    expect(worker?.Props).not.toHaveProperty("assets");
    // The SPA is a stock Vite Website, reached only through the Worker.
    expect(site?.Type).toBe("Cloudflare.Worker");
    expect(site?.Props).toHaveProperty("vite");
    expect(site?.Props).toHaveProperty("workersDev", false);
    expect(Object.keys((worker?.Props as { env?: object } | undefined)?.env ?? {})).toContain(
      "SITE",
    );
  }),
);
