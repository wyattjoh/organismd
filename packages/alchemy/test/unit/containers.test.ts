import { describe, expect, test } from "bun:test";
import { readFileSync } from "node:fs";
import path from "node:path";
import * as Output from "alchemy/Output";
import {
  containerRefusal,
  containerSettings,
  decodeSettings,
  encodeSettings,
  imageRefusal,
  materializedFiles,
  neededMemoryMb,
  provisionalSettings,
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

// The rules organismd checks at Commit too (`src/artifact/containers.rs`
// reads the same table).
const rules = JSON.parse(
  readFileSync(
    path.join(import.meta.dirname, "../../../../tests/fixtures/container-rules.json"),
    "utf8",
  ),
) as {
  instanceTypes: Record<string, number>;
  unknownInstanceTypes: string[];
  maxInstances: { accepted: unknown[]; refused: unknown[] };
  images: { image: string; files: string[]; refusal: string | null }[];
};

describe("parity with organismd's rules", () => {
  test("instance types, own keys only", () => {
    for (const [name, memory] of Object.entries(rules.instanceTypes)) {
      expect(neededMemoryMb(name)).toBe(memory + 256);
      expect(containerRefusal({ image: "busybox", instanceType: name as never })).toBeUndefined();
    }
    for (const name of rules.unknownInstanceTypes) {
      expect(neededMemoryMb(name)).toBeUndefined();
      expect(containerRefusal({ image: "busybox", instanceType: name as never })).toContain(
        "is not one celld knows",
      );
    }
  });

  test("instance caps within organismd's range and exact in JavaScript", () => {
    for (const max of rules.maxInstances.accepted) {
      expect(containerRefusal({ image: "busybox", maxInstances: max as number })).toBeUndefined();
    }
    for (const max of [...rules.maxInstances.refused, Number.MAX_SAFE_INTEGER + 1]) {
      expect(containerRefusal({ image: "busybox", maxInstances: max as number })).toContain(
        "`maxInstances` must be a non-negative integer",
      );
    }
  });

  test("images, including the files organismd materializes", () => {
    const needles: Record<string, string> = {
      file: "is a Dockerfile or a file path",
      reference: "is not a registry image reference",
      cloudflare: "is in Cloudflare's registry",
    };
    for (const { image, files, refusal } of rules.images) {
      const result = imageRefusal(image, files);
      if (refusal === null) {
        expect(result, image).toBeUndefined();
      } else {
        expect(result, image).toContain(needles[refusal]!);
      }
    }
  });
});

describe("materializedFiles", () => {
  test("lists the module, wasm, wrangler.json and assets as organismd writes them", () => {
    expect(
      materializedFiles({
        module: { name: "worker.js", content: "" },
        wasm: [{ name: "lib/math.wasm", content: "" }],
        config: {},
        assets: [{ path: "/logo.png", sha256: "0", size: 1 }],
      }),
    ).toEqual(["worker.js", "lib/math.wasm", "wrangler.json", "assets/logo.png"]);
  });
});

describe("provisionalSettings", () => {
  // A value that waits on another resource's output, as a precreate sees it.
  const cache = { Type: "Cloudflare.KV.Namespace", FQN: "Cache", LogicalId: "Cache", Props: {} };
  const pending = new Output.PropExpr(Output.of(cache as any), "title");

  test("are known once the image, type and cap are, whatever else waits", () => {
    expect(
      provisionalSettings({
        image: "busybox:1.37",
        instanceType: "basic",
        name: pending as never,
        observability: pending as never,
      }),
    ).toEqual({ image: "busybox:1.37", instance_type: "basic", max_instances: 20 });
  });

  test("wait while the image, type or cap does, or is refused", () => {
    expect(provisionalSettings({ image: pending as never })).toBeUndefined();
    expect(
      provisionalSettings({ image: "busybox", maxInstances: pending as never }),
    ).toBeUndefined();
    expect(provisionalSettings({ image: "./Dockerfile" })).toBeUndefined();
  });
});
