import { describe, expect, test } from "bun:test";
import * as Effect from "effect/Effect";
import type { AppView, Client } from "../../src/client.ts";
import {
  deployMember,
  hostnamesOf,
  hostnamesRefusal,
  type OwnApp,
  ownAppChanged,
} from "../../src/component.ts";

describe("hostnamesOf", () => {
  test("lists the domain's name, then its aliases, as organismd normalizes them", () => {
    expect(hostnamesOf(undefined)).toEqual([]);
    expect(hostnamesOf(null)).toEqual([]);
    expect(hostnamesOf("Shop.Example.test.")).toEqual(["shop.example.test"]);
    expect(
      hostnamesOf({
        name: "shop.example.test",
        aliases: ["www.example.test", "SHOP.example.test"],
      }),
    ).toEqual(["shop.example.test", "www.example.test"]);
  });
});

describe("hostnamesRefusal", () => {
  const status = { public: { enabled: true, domains: ["example.test", "apps.example.net"] } };

  test("allows hostnames one label under one of the Organism's public domains", () => {
    expect(hostnamesRefusal([], { public: { enabled: false, domains: [] } })).toBeUndefined();
    expect(hostnamesRefusal(["shop.example.test", "blog.apps.example.net"], status)).toBe(
      undefined,
    );
  });

  test("refuses a domain on an Organism without a public endpoint", () => {
    for (const without of [{}, { public: { enabled: false, domains: [] } }]) {
      expect(hostnamesRefusal(["shop.example.test"], without)).toBe(
        "`domain` needs the Organism's public endpoint, which it doesn't run; remove `domain` or configure organismd's `public` section",
      );
    }
  });

  test("refuses a hostname that isn't one label under a public domain, naming it", () => {
    for (const hostname of ["example.test", "a.b.example.test", "shop.example.com"]) {
      expect(hostnamesRefusal(["ok.example.test", hostname], status)).toBe(
        `\`domain\`: ${hostname} is not one label under a public domain of this Organism (example.test, apps.example.net)`,
      );
    }
  });
});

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
