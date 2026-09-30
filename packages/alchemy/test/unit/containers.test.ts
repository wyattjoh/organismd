import { describe, expect, test } from "bun:test";
import {
  containerRefusal,
  containerSettings,
  decodeSettings,
  encodeSettings,
  imageRefusal,
  neededMemoryMb,
} from "../../src/containers.ts";

describe("imageRefusal", () => {
  test("accepts registry references as organismd does", () => {
    for (const image of [
      "busybox",
      "library/busybox:latest",
      "ghcr.io/owner/app:v1.2",
      "localhost:5000/app",
      "registry.example:443/team/app@sha256:0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef",
    ]) {
      expect(imageRefusal(image)).toBeUndefined();
    }
  });

  test("refuses paths, Dockerfiles, Cloudflare's registry and non-references", () => {
    expect(imageRefusal("./Dockerfile")).toContain("is a Dockerfile or a file path");
    expect(imageRefusal("app/Dockerfile.prod")).toContain("is a Dockerfile or a file path");
    expect(imageRefusal("registry.cloudflare.com/acct/app:1")).toContain(
      "is in Cloudflare's registry",
    );
    for (const image of ["Busybox", "app:", "a//b", "app@sha256:short"]) {
      expect(imageRefusal(image)).toContain("is not a registry image reference");
    }
  });
});

describe("containerRefusal", () => {
  test("ignores Cloudflare's placement and rollout settings", () => {
    expect(
      containerRefusal({
        image: "busybox:1.37",
        name: "box",
        schedulingPolicy: "default",
        rollout: { strategy: "rolling" },
        instances: 0,
      }),
    ).toBeUndefined();
  });

  test("refuses a missing image and runtime settings celld takes from start()", () => {
    expect(containerRefusal({})).toContain("`image` is not set");
    expect(containerRefusal({ image: "busybox", command: ["sh"] })).toContain(
      "`command` is not supported",
    );
    expect(containerRefusal({ image: "busybox", instances: 2 })).toContain(
      "`instances` is not supported",
    );
  });
});

describe("container settings", () => {
  test("carry over with Alchemy's defaults and round-trip through hash.image", () => {
    const settings = containerSettings({ image: "busybox:1.37" });
    expect(settings).toEqual({ image: "busybox:1.37", instance_type: "lite", max_instances: 20 });
    expect(decodeSettings(encodeSettings(settings))).toEqual(settings);
    expect(decodeSettings("sha256:abc")).toBeUndefined();
    expect(decodeSettings(undefined)).toBeUndefined();
  });

  test("need the instance type's memory plus celld's headroom", () => {
    expect(neededMemoryMb(undefined)).toBe(512);
    expect(neededMemoryMb("standard-4")).toBe(12 * 1024 + 256);
    expect(neededMemoryMb("huge")).toBeUndefined();
  });
});
