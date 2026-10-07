import { describe, expect, test } from "bun:test";
import { serviceNotice, serviceOf, urlOf, urlsOf } from "../../src/app.ts";

const view = (tailscale?: Record<string, unknown>) => ({
  name: "shop",
  hosts: ["shop.example"],
  version: null,
  port: 41000,
  nodes: [],
  ...(tailscale === undefined ? {} : { tailscale }),
});

const serving = {
  service: "svc:shop",
  url: "https://shop.tailnet.ts.net",
  state: "serving",
  error: undefined,
};

describe("an App's service", () => {
  test("is absent on an Organism without Tailscale", () => {
    expect(serviceOf(view())).toBeUndefined();
    // Tags alone are what an App without a live service reports.
    expect(serviceOf(view({ tags: ["tag:shop"] }))).toBeUndefined();
    expect(serviceOf(undefined)).toBeUndefined();
  });

  test("reads organismd's name, URL, state and error", () => {
    expect(
      serviceOf(
        view({ tags: ["tag:shop"], service: "svc:shop", url: null, state: "error", error: "x" }),
      ),
    ).toEqual({ service: "svc:shop", url: undefined, state: "error", error: "x" });
    expect(
      serviceOf(view({ service: "svc:shop", url: serving.url, state: "serving", error: null })),
    ).toEqual(serving);
  });
});

describe("an App's URL", () => {
  test("is its Node's port on loopback on an Organism without Tailscale", () => {
    expect(urlOf(undefined, 41000)).toBe("http://127.0.0.1:41000");
    expect(urlOf(undefined, undefined)).toBeUndefined();
  });

  test("is its service's on an Organism with Tailscale", () => {
    expect(urlOf(serving, 41000)).toBe("https://shop.tailnet.ts.net");
    // Not the port, while the service's URL isn't known yet.
    expect(urlOf({ ...serving, url: undefined }, 41000)).toBeUndefined();
  });
});

describe("an App's URLs", () => {
  test("are the Hosts' on an Organism without Tailscale", () => {
    expect(urlsOf(["shop.example", "localhost:8080"], undefined)).toEqual([
      "http://shop.example",
      "http://localhost:8080",
    ]);
    expect(urlsOf([], undefined)).toEqual([]);
  });

  test("put the service's URL ahead of the Hosts'", () => {
    expect(urlsOf(["shop.example"], serving)).toEqual([
      "https://shop.tailnet.ts.net",
      "http://shop.example",
    ]);
    expect(urlsOf([], serving)).toEqual(["https://shop.tailnet.ts.net"]);
  });

  test("leave out a service whose URL isn't known yet", () => {
    expect(urlsOf(["shop.example"], { ...serving, url: undefined })).toEqual([
      "http://shop.example",
    ]);
  });
});

describe("a deploy's notice about the service", () => {
  test("names a state that isn't serving", () => {
    for (const state of ["awaitingApproval", "conflict", "error"]) {
      expect(serviceNotice("Shop", { ...serving, state })).toContain(
        `App Shop's Tailscale Service svc:shop is ${state === "awaitingApproval" ? "" : "in "}${state}`,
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
