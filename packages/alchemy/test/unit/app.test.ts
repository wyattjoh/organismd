import { describe, expect, test } from "bun:test";
import {
  createBody,
  publicEndpointOf,
  serviceNotice,
  serviceOf,
  updateBody,
  urlOf,
} from "../../src/app.ts";

const view = (tailscale?: Record<string, unknown>) => ({
  name: "shop",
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

describe("an App's public endpoint", () => {
  const config = (setting?: { hostname: string | undefined }) => ({
    memoryMb: undefined,
    placementWeight: undefined,
    env: {},
    tailscaleTags: undefined,
    public: setting,
    workerServices: undefined,
  });

  test("is left out of a create without one", () => {
    expect(createBody("shop", "owner", config())).toEqual({ name: "shop", owner: "owner" });
  });

  test("is sent on create when set", () => {
    expect(createBody("shop", "owner", config({ hostname: undefined })).public).toEqual({});
    expect(createBody("shop", "owner", config({ hostname: "shop.example.com" })).public).toEqual({
      hostname: "shop.example.com",
    });
  });

  test("is set or changed by an update, and cleared with null once removed", () => {
    expect(updateBody(config({ hostname: "store.example.com" })).public).toEqual({
      hostname: "store.example.com",
    });
    expect(updateBody(config({ hostname: undefined })).public).toEqual({});
    expect(updateBody(config()).public).toBeNull();
  });

  test("reads the hostname and URL organismd reports", () => {
    expect(publicEndpointOf(view())).toEqual({ hostname: undefined, url: undefined });
    expect(publicEndpointOf(undefined)).toEqual({ hostname: undefined, url: undefined });
    expect(publicEndpointOf({ ...view(), public: { hostname: "shop.example.com" } })).toEqual({
      hostname: "shop.example.com",
      url: "https://shop.example.com",
    });
    expect(
      publicEndpointOf({
        ...view(),
        public: { hostname: "shop.example.com", url: "https://shop.example.com" },
      }),
    ).toEqual({ hostname: "shop.example.com", url: "https://shop.example.com" });
  });

  test("leaves a default hostname to organismd until it reports one", () => {
    expect(publicEndpointOf({ ...view(), public: {} })).toEqual({
      hostname: undefined,
      url: undefined,
    });
  });
});
