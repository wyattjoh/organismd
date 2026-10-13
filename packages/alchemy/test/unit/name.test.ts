import { expect, test } from "bun:test";
import { ResourceContext } from "alchemy/ResourceContext";
import { Stack } from "alchemy/Stack";
import { Stage } from "alchemy/Stage";
import * as Effect from "effect/Effect";
import {
  defaultScriptName,
  isScriptName,
  MAX_SCRIPT_NAME,
  normalizeScriptName,
} from "../../src/name.ts";

test("follows celld's script-name rules", () => {
  for (const name of ["a", "shop", "shop-2", "0x", "a".repeat(MAX_SCRIPT_NAME)]) {
    expect(isScriptName(name)).toBe(true);
  }
  for (const name of ["", "-a", "a-", "Shop", "a_b", "_organism", "a.b", "a".repeat(64)]) {
    expect(isScriptName(name)).toBe(false);
  }
});

test("normalizes generated names to script names", () => {
  expect(normalizeScriptName("My_Stack-Shop-dev-abc123")).toBe("my-stack-shop-dev-abc123");
  expect(normalizeScriptName("_Stack--Shop_")).toBe("stack-shop");
  expect(isScriptName(normalizeScriptName("x.y.z-DEV"))).toBe(true);
});

/**
 * The default script name of logical ID `id` in stack `stack` at `stage`.
 */
const generated = (stack: string, stage: string, id: string, instanceId = "00".repeat(16)) =>
  Effect.runPromise(
    defaultScriptName(id, instanceId).pipe(
      Effect.provideService(Stack, { name: stack, stage } as any),
      Effect.provideService(Stage, stage),
      Effect.provideService(ResourceContext, {
        logicalId: id,
        fqn: id,
        instanceId,
        type: "Cloudflare.Worker",
      }),
    ),
  );

test("generates script names that are DNS labels under Alchemy's default stages", async () => {
  // `live_$USER` is `alchemy deploy`'s default stage, and $USER is unvalidated.
  expect(await generated("Shop", "live_wyatt.johnson", "Website")).toBe(
    "shop-website-live-wyatt-johnson-aaaaaaaaaaaaaaaa",
  );
  expect(await generated("Shop", "dev_wyattjoh", "Backend_Api")).toBe(
    "shop-backend-api-dev-wyattjoh-aaaaaaaaaaaaaaaa",
  );
});

test("generates script names that are DNS labels for any stack, stage or logical ID", async () => {
  const stacks = ["Shop", "My Shop!", "1shop", "_shop_"];
  const stages = ["live_wyatt.johnson", "PROD", "pr-123", "a__b--c"];
  const ids = ["Website", "Backend_Api", "x".repeat(80)];
  for (const stack of stacks) {
    for (const stage of stages) {
      for (const id of ids) {
        expect(isScriptName(await generated(stack, stage, id, "ff".repeat(16)))).toBe(true);
      }
    }
  }
});
