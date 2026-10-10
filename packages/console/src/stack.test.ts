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
  "the console App has no public endpoint",
  Effect.gen(function* () {
    const stack = yield* ConsoleStack.pipe(Effect.provideService(Stage, "unit"));
    const app = Object.values(stack.resources).find((resource) => resource.Type === "Organism.App");
    expect(app?.Props).toHaveProperty("name", "console");
    expect(app?.Props).not.toHaveProperty("public");
  }),
);
