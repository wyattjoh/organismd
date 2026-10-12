import { describe, expect, test } from "bun:test";
import { createBody, serviceNotice } from "../../src/app.ts";

const serving = {
  service: "svc:shop",
  url: "https://shop.tailnet.ts.net",
  state: "serving",
  error: undefined,
};

const settings = (overrides: Partial<Parameters<typeof createBody>[2]> = {}) => ({
  memoryMb: undefined,
  placementWeight: undefined,
  nodeEnv: {},
  ...overrides,
});

describe("a deploy's notice about a Worker's service", () => {
  test("names a state that isn't serving", () => {
    for (const state of ["awaitingApproval", "conflict", "error"]) {
      expect(serviceNotice("Shop", { ...serving, state })).toContain(
        `Worker Shop's Tailscale Service svc:shop is ${state === "awaitingApproval" ? "" : "in "}${state}`,
      );
    }
    expect(serviceNotice("Shop", { ...serving, state: "conflict", error: "owned by x" })).toContain(
      "in conflict: owned by x",
    );
  });

  test("says nothing while it serves, is defined, or doesn't exist", () => {
    expect(serviceNotice("Shop", serving)).toBeUndefined();
    expect(serviceNotice("Shop", { ...serving, state: "defining" })).toBeUndefined();
    expect(serviceNotice("Shop", undefined)).toBeUndefined();
  });
});

describe("an App's create", () => {
  test("names the App and its owner, leaving unset settings out", () => {
    expect(createBody("shop", "owner", settings())).toEqual({ name: "shop", owner: "owner" });
  });

  test("carries the App-wide settings, the Node env as env", () => {
    expect(
      createBody(
        "shop",
        "owner",
        settings({ memoryMb: 512, placementWeight: 2, nodeEnv: { RUST_LOG: "info" } }),
      ),
    ).toEqual({
      name: "shop",
      owner: "owner",
      memoryMb: 512,
      placementWeight: 2,
      env: { RUST_LOG: "info" },
    });
  });
});
