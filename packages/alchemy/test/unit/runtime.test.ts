import { describe, expect, test } from "bun:test";
import { tagConsole } from "../../src/runtime.ts";

describe("the console tag", () => {
  // Record the calls passed through to the original console.
  const recording = () => {
    const calls: [string, ...unknown[]][] = [];
    const record =
      (level: string) =>
      (...args: unknown[]) =>
        calls.push([level, ...args]);
    const target = {
      debug: record("debug"),
      error: record("error"),
      info: record("info"),
      log: record("log"),
      warn: record("warn"),
      trace: record("trace"),
    };
    return { calls, target };
  };

  test("prefixes every console method's output with the Worker's tag", () => {
    const { calls, target } = recording();
    tagConsole(target, "shop-api");
    for (const level of ["debug", "error", "info", "log", "warn"] as const) {
      target[level](level, "message");
    }
    expect(calls).toEqual([
      ["debug", "[organism:shop-api] debug message"],
      ["error", "[organism:shop-api] error message"],
      ["info", "[organism:shop-api] info message"],
      ["log", "[organism:shop-api] log message"],
      ["warn", "[organism:shop-api] warn message"],
    ]);
  });

  test("tags each line of a multi-line message as its own call", () => {
    const { calls, target } = recording();
    tagConsole(target, "shop-api");
    target.error("first\nsecond\r\nthird");
    target.log("trailing\n");
    expect(calls).toEqual([
      ["error", "[organism:shop-api] first"],
      ["error", "[organism:shop-api] second"],
      ["error", "[organism:shop-api] third"],
      ["log", "[organism:shop-api] trailing"],
      ["log", "[organism:shop-api] "],
    ]);
  });

  test("keeps objects and error stacks readable", () => {
    const { calls, target } = recording();
    tagConsole(target, "a");
    const circular: Record<string, unknown> = {};
    circular.self = circular;
    target.log("n", 1, { ok: true }, [1, "x"], undefined, null, 10n, circular);
    target.log();
    const error = new Error("boom");
    error.stack = "Error: boom\n    at handler (entry.js:1:1)";
    target.error("failed:", error);
    expect(calls).toEqual([
      ["log", '[organism:a] n 1 {"ok":true} [1,"x"]  null 10 [object Object]'],
      ["log", "[organism:a] "],
      ["error", "[organism:a] failed: Error: boom"],
      ["error", "[organism:a]     at handler (entry.js:1:1)"],
    ]);
  });

  test("leaves the other console methods alone", () => {
    const { calls, target } = recording();
    tagConsole(target, "a");
    target.trace("t");
    expect(calls).toEqual([["trace", "t"]]);
  });
});
