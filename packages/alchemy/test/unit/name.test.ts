import { expect, test } from "bun:test";
import { isScriptName, MAX_SCRIPT_NAME, normalizeScriptName } from "../../src/name.ts";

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
