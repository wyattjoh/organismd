import { describe, expect } from "bun:test";
import { Stage } from "alchemy/Stage";
import * as Test from "@alchemy.run/test/Bun";
import * as Cause from "effect/Cause";
import * as ConfigProvider from "effect/ConfigProvider";
import * as Effect from "effect/Effect";
import * as Exit from "effect/Exit";
import * as Redacted from "effect/Redacted";
import * as Organism from "@wyattjoh/organism-alchemy";
import ConsoleStack from "../alchemy.run.ts";

// Compiles the console's stack in local mode, so no Organism is needed and
// nothing is contacted. Each case brings its own environment.
const deploy = { ORGANISM_URL: "http://127.0.0.1:1", ORGANISM_API_TOKEN: "deploy-credential" };
const { test } = Test.make({ providers: Organism.providers(), dev: true, sidecar: false });

const compile = (env: Record<string, string>) =>
  ConsoleStack.pipe(
    Effect.provideService(Stage, "unit"),
    Effect.provideService(ConfigProvider.ConfigProvider, ConfigProvider.fromEnvRecord(env)),
  );

test(
  "the console is its Worker, named console, serving a private Vite SPA",
  Effect.gen(function* () {
    const stack = yield* compile({ ...deploy, ORGANISM_RUNTIME_TOKEN: "runtime-observer" });
    const resources = Object.values(stack.resources);
    const worker = resources.find((resource) => resource.LogicalId === "Console");
    const site = resources.find((resource) => resource.LogicalId === "ConsoleSite");
    expect(worker?.Props).toHaveProperty("name", "console");
    expect(worker?.Props).not.toHaveProperty("domain");
    expect(worker?.Props).not.toHaveProperty("assets");
    // The SPA is a stock Vite Website, reached only through the Worker.
    expect(site?.Type).toBe("Cloudflare.Worker");
    expect(site?.Props).toHaveProperty("vite");
    expect(site?.Props).toHaveProperty("workersDev", false);
    const env = (worker?.Props as { env?: Record<string, unknown> } | undefined)?.env ?? {};
    expect(Object.keys(env)).toContain("SITE");
    // The Worker holds the runtime token and never the deploy credential.
    const secrets = Object.values(env).flatMap((value) =>
      Redacted.isRedacted(value) ? [Redacted.value(value)] : [],
    );
    expect(secrets).toEqual(["runtime-observer"]);
    expect(resources.some((resource) => resource.Type === "Organism.ApiToken")).toBe(false);
  }),
);

describe("without a runtime token, the stack keeps an observer token of its own", () => {
  for (const [title, runtime] of [
    ["unset", {}],
    ["blank", { ORGANISM_RUNTIME_TOKEN: " " }],
  ] as const) {
    test(
      title,
      Effect.gen(function* () {
        const stack = yield* compile({ ...deploy, ...runtime });
        const resources = Object.values(stack.resources);
        const token = resources.find((resource) => resource.LogicalId === "ConsoleToken");
        expect(token?.Type).toBe("Organism.ApiToken");
        expect(token?.Props).toEqual({ role: "observer" });
        const worker = resources.find((resource) => resource.LogicalId === "Console");
        const env = (worker?.Props as { env?: Record<string, unknown> } | undefined)?.env ?? {};
        expect(Object.keys(env)).toContain("ORGANISM_API_TOKEN");
        const secrets = Object.values(env).filter((value) => Redacted.isRedacted(value));
        expect(secrets).toEqual([]);
      }),
    );
  }
});

test(
  "a runtime token that is the deploy credential is refused",
  Effect.gen(function* () {
    const exit = yield* Effect.exit(
      compile({ ...deploy, ORGANISM_RUNTIME_TOKEN: "deploy-credential" }),
    );
    const message = Exit.isFailure(exit) ? Cause.pretty(exit.cause) : "deployed";
    expect(message).toContain("ORGANISM_RUNTIME_TOKEN is the token that deploys");
    expect(message).not.toContain("deploy-credential");
  }),
);
