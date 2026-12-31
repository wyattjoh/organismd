import { describe, expect, test } from "bun:test";
import * as Cloudflare from "@alchemy.run/cloudflare";
import * as Effect from "effect/Effect";
import {
  appSettingsOf,
  appSettingsRefusal,
  settingsChange,
  tagsRefusal,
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
        tailscale: { tags: ["tag:web"] },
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
