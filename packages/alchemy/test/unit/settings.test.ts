import { describe, expect, test } from "bun:test";
import * as Cloudflare from "@alchemy.run/cloudflare";
import * as Effect from "effect/Effect";
import {
  appSettingsOf,
  appSettingsRefusal,
  appTagsOf,
  appTagsRefusal,
  primaryTagsRefusal,
  settingsChange,
  tagsRefusal,
  type OrganismWorkerOptions,
} from "../../src/settings.ts";
import * as Organism from "../../src/index.ts";

describe("the `organism` key on Worker props", () => {
  // Type-checked by `tsc`; never run.
  const declare = () => {
    Cloudflare.Worker("Api", {
      main: "./api.ts",
      organism: {
        memoryMb: 512,
        nodeEnv: { RUST_LOG: "info" },
        recordRequests: false,
        tailscale: { tags: ["tag:web"], appTags: ["tag:web"] },
      },
    });
    Cloudflare.Website.Vite("Site", { organism: { memoryMb: 512 } });
    // @ts-expect-error a typo in a setting's name
    Cloudflare.Worker("Api", { main: "./api.ts", organism: { memoryMB: 512 } });
    // @ts-expect-error the old placement setting is no longer supported
    Cloudflare.Worker("Api", { main: "./api.ts", organism: { placementWeight: 2 } });
    // @ts-expect-error a typo in a nested setting's name
    Cloudflare.Worker("Api", { main: "./api.ts", organism: { tailscale: { tag: ["tag:web"] } } });
    return Effect.gen(function* () {
      const worker = yield* Cloudflare.Worker("Api", { main: "./api.ts" });
      const app: Organism.OrganismAttributes["app"] = undefined;
      return [Organism.attributesOf(worker).app, Organism.attributesOf(worker).service, app];
    });
  };

  test("type-checks on Workers and Websites", () => {
    expect(declare).toBeFunction();
  });
});

describe("appSettingsOf", () => {
  test("takes each App-wide setting from whichever member sets it", () => {
    expect(
      appSettingsOf([
        { id: "Greeter", options: { memoryMb: 512, tailscale: { tags: ["tag:web"] } } },
        { id: "Api", options: { nodeEnv: { RUST_LOG: "info" } } },
        { id: "Front", options: { recordRequests: false } },
      ]),
    ).toEqual({ memoryMb: 512, nodeEnv: { RUST_LOG: "info" }, recordRequests: false });
  });

  test("leaves every setting to organismd when no member sets one", () => {
    expect(appSettingsOf([{ id: "Api", options: undefined }])).toEqual({
      memoryMb: undefined,
      nodeEnv: {},
      recordRequests: undefined,
    });
  });
});

describe("appSettingsRefusal", () => {
  test("allows two members giving a setting one value", () => {
    expect(
      appSettingsRefusal([
        { id: "Greeter", options: { memoryMb: 512, nodeEnv: { A: "1", B: "2" } } },
        { id: "Api", options: { memoryMb: 512, nodeEnv: { B: "2", A: "1" } } },
      ]),
    ).toBeUndefined();
  });

  test("allows one value State gave back in another key order", () => {
    expect(
      appSettingsRefusal([
        { id: "Greeter", options: { outbound: [{ ports: [5432], machine: "db" }] } },
        { id: "Api", options: { outbound: [{ machine: "db", ports: [5432] }] } },
      ]),
    ).toBeUndefined();
  });

  test("refuses two members giving a setting different values, naming both", () => {
    expect(
      appSettingsRefusal([
        { id: "Greeter", options: { tailscale: { tags: ["tag:web"] } } },
        { id: "Api", options: { memoryMb: 512 } },
        { id: "Front", options: { memoryMb: 256 } },
      ]),
    ).toBe(
      "Workers Api and Front set `organism.memoryMb` to 512 and 256, but the Workers of one App share its Node; set it on one of them, or give both one value",
    );
    expect(
      appSettingsRefusal([
        { id: "Greeter", options: { nodeEnv: { A: "1" } } },
        { id: "Api", options: { nodeEnv: { A: "2" } } },
      ]),
    ).toContain('Workers Greeter and Api set `organism.nodeEnv` to {"A":"1"} and {"A":"2"}');
    expect(
      appSettingsRefusal([
        { id: "Greeter", options: { recordRequests: false } },
        { id: "Api", options: { recordRequests: true } },
      ]),
    ).toContain("Workers Greeter and Api set `organism.recordRequests` to false and true");
  });
});

describe("a storage warning limit", () => {
  const limit = (storageWarnAtMb: unknown) => [
    { id: "Api", options: { storageWarnAtMb } as OrganismWorkerOptions },
  ];

  // Without `skip`, as in reconcile, where an output has become its value.
  test("is refused once resolved unless it is a positive whole number", () => {
    for (const value of [0, -1, 1.5, "512", null]) {
      expect(appSettingsRefusal(limit(value))).toBe(
        "Worker Api: `organism.storageWarnAtMb` must be a whole number of MB greater than 0",
      );
    }
    expect(appSettingsRefusal(limit(512))).toBeUndefined();
  });

  test("waits while it is unknown", () => {
    const unknown = Symbol("unknown");
    expect(appSettingsRefusal(limit(unknown), (value) => value === unknown)).toBeUndefined();
  });
});

describe("an App's tags", () => {
  const sets = (id: string, appTags?: string[], tags?: string[]) => ({
    id,
    options: { tailscale: { appTags, tags } },
  });

  test("come from whichever member sets them, and two agree in any order", () => {
    const members = [
      sets("Api"),
      sets("Mail", ["tag:a", "tag:b"]),
      sets("Web", ["tag:B", "tag:a"]),
    ];
    expect(appSettingsRefusal(members)).toBeUndefined();
    expect(appTagsOf(members)).toEqual(["tag:a", "tag:b"]);
    expect(appTagsOf([sets("Api")])).toBeUndefined();
  });

  test("are refused when two members differ", () => {
    expect(appSettingsRefusal([sets("Api", ["tag:a"]), sets("Mail", ["tag:b"])])).toContain(
      'Workers Api and Mail set `organism.tailscale.appTags` to ["tag:a"] and ["tag:b"]',
    );
  });

  test("are refused when the primary Worker's own differ, and no other Worker's", () => {
    const members = [sets("Mail", ["tag:app"], ["tag:mail"]), sets("Api", undefined, ["tag:api"])];
    expect(primaryTagsRefusal(members, "Api")).toContain(
      'Worker Mail sets `organism.tailscale.appTags` to ["tag:app"], but Api, the App\'s primary Worker, sets `organism.tailscale.tags` to ["tag:api"]',
    );
    const agreeing = [sets("Mail", ["tag:app"], ["tag:mail"]), sets("Api", undefined, ["tag:app"])];
    expect(primaryTagsRefusal(agreeing, "Api")).toBeUndefined();
    expect(primaryTagsRefusal([sets("Api", undefined, ["tag:api"])], "Api")).toBeUndefined();
  });

  test("are refused on an Organism without Tailscale or App machines it knows of", () => {
    const tags = ["tag:app"];
    expect(appTagsRefusal(tags, { tailscale: { enabled: false } })).toContain("runs no Tailscale");
    expect(appTagsRefusal(tags, { tailscale: { enabled: true } })).toContain("upgrade it");
    for (const appMachines of [true, false]) {
      expect(appTagsRefusal(tags, { tailscale: { enabled: true, appMachines } })).toBeUndefined();
    }
    expect(appTagsRefusal(undefined, {})).toBeUndefined();
  });
});

describe("an App's settings update", () => {
  test("ignores the removed setting in an older daemon's view", () => {
    const view = { name: "api", version: null, port: 20000, instances: [], placementWeight: 2 };
    expect(
      settingsChange({ memoryMb: undefined, nodeEnv: {}, recordRequests: undefined }, view),
    ).toBeUndefined();
  });

  test("turns recording off, and back on when the App's differs from what is declared", () => {
    const view = { name: "api", version: null, port: 20000, instances: [] };
    const declaring = (recordRequests: boolean | undefined) => ({
      memoryMb: undefined,
      nodeEnv: {},
      recordRequests,
    });
    expect(settingsChange(declaring(false), view)).toEqual({ recordRequests: false });
    const off = { ...view, recordRequests: false };
    expect(settingsChange(declaring(false), off)).toBeUndefined();
    expect(settingsChange(declaring(undefined), off)).toEqual({ recordRequests: true });
    // A daemon without the setting is never sent it unasked.
    expect(settingsChange(declaring(true), view)).toBeUndefined();
  });

  test("clears an unset memory limit and only sends supported settings", () => {
    expect(
      settingsChange(
        { memoryMb: undefined, nodeEnv: { RUST_LOG: "info" }, recordRequests: undefined },
        { name: "api", version: null, port: 20000, instances: [], memoryMb: 256 },
      ),
    ).toEqual({ memoryMb: null, env: { RUST_LOG: "info" } });
  });
});

describe("tagsRefusal", () => {
  test("allows tags on an Organism with Tailscale, and no tags on any", () => {
    expect(tagsRefusal(["tag:web"], { tailscale: { enabled: true } })).toBeUndefined();
    expect(tagsRefusal(undefined, {})).toBeUndefined();
  });

  test("refuses tags on an Organism without Tailscale", () => {
    expect(tagsRefusal(["tag:web"], { tailscale: { enabled: false } })).toBe(
      "`organism.tailscale.tags` tags the Worker's own Tailscale Service, and this Organism runs no Tailscale; remove them",
    );
  });
});
