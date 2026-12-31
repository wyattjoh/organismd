import { describe, expect, test } from "bun:test";
import { serviceNotice } from "../../src/service.ts";

const serving = {
  service: "svc:shop",
  url: "https://shop.tailnet.ts.net",
  state: "serving",
  error: undefined,
};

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

  test("names the machine that serves the primary Worker of its App", () => {
    const machine = { ...serving, service: "shop", state: "error", error: "the name is taken" };
    expect(serviceNotice("Shop", machine)).toContain(
      "Worker Shop's Tailscale machine shop is in error: the name is taken",
    );
  });

  test("says nothing while it serves, is defined, or doesn't exist", () => {
    expect(serviceNotice("Shop", serving)).toBeUndefined();
    expect(serviceNotice("Shop", { ...serving, state: "defining" })).toBeUndefined();
    expect(serviceNotice("Shop", undefined)).toBeUndefined();
  });
});
