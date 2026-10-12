import { describe, expect, test } from "bun:test";
import * as Effect from "effect/Effect";
import type { AppView, Client } from "../../src/client.ts";
import { createBody, deployMember, type OwnApp, ownAppChanged } from "../../src/component.ts";

/**
 * A member's `organism` attribute as a deploy that named its App records it.
 */
const recorded: OwnApp = {
  app: "api",
  anchor: false,
  commits: false,
  version: "v1",
  port: 20000,
  artifact: "a1",
  workersDev: true,
  secrets: undefined,
  revokePending: false,
};

describe("ownAppChanged", () => {
  test("plans no change for a member as it last deployed", () => {
    expect(ownAppChanged({}, recorded, false)).toBe(false);
  });

  test("plans an update for a member that recorded no App", () => {
    expect(ownAppChanged({}, { ...recorded, app: undefined }, false)).toBe(true);
  });
});

describe("deployMember", () => {
  /**
   * A client whose `GET /apps/{name}` answers `view`.
   */
  const clientWith = (view: AppView | undefined) =>
    ({ getApp: () => Effect.succeed(view) }) as unknown as Client;
  const worker = {
    script: "greeter",
    artifact: "a2",
    workersDev: true,
    hostnames: [],
    options: undefined,
    serviceUrl: "https://greeter.tailnet.ts.net",
  };
  const view = { name: "api", port: 20000, version: "v1", workers: [] } as unknown as AppView;

  test("reports its own Service URL before its App exists", async () => {
    const { url, urls } = await Effect.runPromise(
      deployMember(clientWith(undefined), worker, [], undefined),
    );
    expect(url).toBe("https://greeter.tailnet.ts.net");
    expect(urls).toEqual(["https://greeter.tailnet.ts.net"]);
  });

  test("reports no loopback URL, which serves the anchor, unless it is the anchor", async () => {
    const own = { ...worker, serviceUrl: undefined };
    const member = await Effect.runPromise(deployMember(clientWith(view), own, [], recorded));
    expect(member.url).toBeUndefined();
    expect(member.urls).toEqual([]);
    const anchor = await Effect.runPromise(
      deployMember(clientWith(view), own, [], { ...recorded, anchor: true }),
    );
    expect(anchor.url).toBe("http://127.0.0.1:20000");
  });
});

const settings = (overrides: Partial<Parameters<typeof createBody>[2]> = {}) => ({
  memoryMb: undefined,
  placementWeight: undefined,
  nodeEnv: {},
  ...overrides,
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
