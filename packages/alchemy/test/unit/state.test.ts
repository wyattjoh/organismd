import { afterEach, beforeEach, describe, expect, test } from "bun:test";
import { BunServices } from "@effect/platform-bun";
import { AlchemyContext } from "alchemy/AlchemyContext";
import { Stack } from "alchemy/Stack";
import { State } from "alchemy/State";
import * as ConfigProvider from "effect/ConfigProvider";
import * as Effect from "effect/Effect";
import * as FetchHttpClient from "effect/unstable/http/FetchHttpClient";
import { state } from "../../src/state.ts";

const stack = {
  name: "Test",
  stage: "unit",
  resources: {},
  bindings: {},
  actions: {},
  output: undefined,
} as any;

const requests: string[] = [];
const realFetch = globalThis.fetch;

beforeEach(() => {
  requests.length = 0;
  globalThis.fetch = (async (input: Request | URL | string) => {
    requests.push(input instanceof Request ? input.url : String(input));
    throw new Error("unexpected network request");
  }) as unknown as typeof globalThis.fetch;
});
afterEach(() => {
  globalThis.fetch = realFetch;
});

/**
 * Builds the state layer for a run in `dev` or live mode, with no Organism
 * environment and no profile registry.
 */
const run = <A>(effect: Effect.Effect<A, any, any>, dev: boolean) =>
  Effect.runPromise(
    effect.pipe(
      Effect.provide(state()),
      Effect.provideService(AlchemyContext, { dotAlchemy: "", dev, adopt: false }),
      Effect.provideService(Stack, stack),
      Effect.provideService(ConfigProvider.ConfigProvider, ConfigProvider.fromUnknown({})),
      Effect.provide(FetchHttpClient.layer),
      Effect.provide(BunServices.layer),
    ) as Effect.Effect<A>,
  );

const resolveState = Effect.gen(function* () {
  const service = yield* yield* State;
  return service;
});

describe("Organism state", () => {
  test("under alchemy dev the state is Alchemy's local store without Organism credentials or network", async () => {
    const service = await run(resolveState, true);
    expect(service.id).toBe("local");
    expect(requests).toEqual([]);
  });

  test("live state still requires Organism credentials, and sends no request without them", async () => {
    await expect(run(resolveState, false)).rejects.toThrow("profile edit");
    expect(requests).toEqual([]);
  });
});
