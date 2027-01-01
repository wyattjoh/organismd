import { describe, expect, test } from "bun:test";
import * as Effect from "effect/Effect";
import * as Exit from "effect/Exit";
import type { AppView, Client } from "../../src/client.ts";
import {
  createBody,
  deployMember,
  type OwnApp,
  ownAppChanged,
  refuseNewerSettings,
} from "../../src/component.ts";

/**
 * A member's `organism` attribute as a deploy that named its App records it.
 */
const recorded: OwnApp = {
  app: "api",
  primary: false,
  commits: false,
  version: "v1",
  port: 20000,
  artifact: "a1",
  workersDev: true,
  secrets: undefined,
};

describe("ownAppChanged", () => {
  test("plans no change for a member as it last deployed", () => {
    expect(ownAppChanged({}, recorded, false)).toBe(false);
  });

  test("plans no change for settings State gives back in another order", () => {
    const options = { tailscale: { appTags: ["tag:app"], tags: ["tag:api"] } };
    const declared = { tailscale: { tags: ["tag:api"], appTags: ["tag:app"] } };
    const previous = { ...recorded, options };
    expect(ownAppChanged({ organism: declared }, previous, false)).toBe(false);
    declared.tailscale.appTags = ["tag:other"];
    expect(ownAppChanged({ organism: declared }, previous, false)).toBe(true);
  });

  test("ignores the order State returns a destination's keys in", () => {
    const outbound = [{ ports: [5432], machine: "db" }];
    const options = { outbound: [{ machine: "db", ports: [5432] }] };
    expect(ownAppChanged({ organism: { outbound } }, { ...recorded, options }, false)).toBe(false);
    expect(ownAppChanged({ organism: {} }, { ...recorded, options }, false)).toBe(true);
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

  test("reports no loopback URL, which serves the primary Worker, unless it is the primary Worker", async () => {
    const own = { ...worker, serviceUrl: undefined };
    const member = await Effect.runPromise(deployMember(clientWith(view), own, [], recorded));
    expect(member.url).toBeUndefined();
    expect(member.urls).toEqual([]);
    const primary = await Effect.runPromise(
      deployMember(clientWith(view), own, [], { ...recorded, primary: true }),
    );
    expect(primary.url).toBe("http://127.0.0.1:20000");
  });

  test("still reads the primary Worker from State saved before the rename", async () => {
    const { primary: _, commits: __, ...saved } = recorded;
    const before = { ...saved, anchor: true } as OwnApp;
    expect(ownAppChanged({}, before, true)).toBe(false);
    const { organism, url } = await Effect.runPromise(
      deployMember(clientWith(view), { ...worker, serviceUrl: undefined }, [], before),
    );
    expect(url).toBe("http://127.0.0.1:20000");
    expect(organism.primary).toBe(true);
    expect("anchor" in organism).toBe(false);
  });
});

const settings = (overrides: Partial<Parameters<typeof createBody>[2]> = {}) => ({
  memoryMb: undefined,
  nodeEnv: {},
  recordRequests: undefined,
  ...overrides,
});

describe("an App's create", () => {
  test("names the App and its owner, leaving unset settings out", () => {
    expect(createBody("shop", "owner", settings())).toEqual({ name: "shop", owner: "owner" });
  });

  test("carries the App-wide settings, the Node env as env", () => {
    expect(
      createBody("shop", "owner", settings({ memoryMb: 512, nodeEnv: { RUST_LOG: "info" } })),
    ).toEqual({
      name: "shop",
      owner: "owner",
      memoryMb: 512,
      env: { RUST_LOG: "info" },
    });
  });

  test("sends recordRequests only when it turns recording off", () => {
    expect(createBody("shop", "owner", settings({ recordRequests: true }))).not.toHaveProperty(
      "recordRequests",
    );
    expect(createBody("shop", "owner", settings({ recordRequests: false }))).toMatchObject({
      recordRequests: false,
    });
  });

  test("never creates an App protected", () => {
    expect(createBody("shop", "owner", settings({ protect: true }))).not.toHaveProperty("protect");
  });

  test("refuses storageWarnAtMb on a daemon too old for it", async () => {
    const run = (status: object, storageWarnAtMb: number | undefined) =>
      Effect.runPromiseExit(
        refuseNewerSettings(
          { status: () => Effect.succeed(status) } as unknown as Client,
          "shop",
          settings({ storageWarnAtMb }),
        ),
      );
    expect(String((await run({}, 5)) as unknown)).toContain("organism.storageWarnAtMb");
    expect(Exit.isSuccess(await run({ workerdStorageWarning: true }, 5))).toBe(true);
    expect(Exit.isSuccess(await run({}, undefined))).toBe(true);
  });

  test("refuses protect on a daemon too old for it", async () => {
    const run = (status: object, protect: boolean | undefined) =>
      Effect.runPromiseExit(
        refuseNewerSettings(
          { status: () => Effect.succeed(status) } as unknown as Client,
          "shop",
          settings({ protect }),
        ),
      );
    expect(String((await run({}, true)) as unknown)).toContain("organism.protect: true");
    expect(Exit.isSuccess(await run({ workerdProtect: true }, true))).toBe(true);
    expect(Exit.isSuccess(await run({}, false))).toBe(true);
  });

  test("refuses to turn recording off on a daemon too old for it", async () => {
    const run = (status: object, recordRequests: boolean | undefined) =>
      Effect.runPromiseExit(
        refuseNewerSettings(
          { status: () => Effect.succeed(status) } as unknown as Client,
          "shop",
          settings({ recordRequests }),
        ),
      );
    expect(String((await run({}, false)) as unknown)).toContain("too old");
    expect(Exit.isSuccess(await run({ workerdRecordRequests: true }, false))).toBe(true);
    expect(Exit.isSuccess(await run({}, undefined))).toBe(true);
  });
});
