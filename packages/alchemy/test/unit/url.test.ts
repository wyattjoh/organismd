import { describe, expect, test } from "bun:test";
import * as Cloudflare from "@alchemy.run/cloudflare";
import type { BindingRow } from "../../src/bindings.ts";
import { envConfig, workerEnv } from "../../src/env.ts";
import {
  hostnamesOf,
  hostnamesRefusal,
  selfUrlNames,
  selfUrlOf,
  selfUrlRefusal,
} from "../../src/url.ts";

const tailnet = { tailscale: { enabled: true, magicDnsSuffix: "tailnet-1234.ts.net" } };
const plain = { tailscale: { enabled: false } };

// `Cloudflare.Worker.URL` in `env` under VITE_PUBLIC_URL, and yielded by an
// Effect-native Worker under WORKER_URL, as the stock binding layers record
// them.
const rows: BindingRow[] = [
  { sid: "VITE_PUBLIC_URL", data: { bindings: [{ type: "self_url", name: "VITE_PUBLIC_URL" }] } },
  { sid: "WORKER_URL", data: { bindings: [{ type: "self_url", name: "WORKER_URL" }] } },
];

describe("selfUrlOf", () => {
  test("is the domain's name, else the Worker's own Service URL", () => {
    expect(selfUrlOf({ domain: "Shop.example.test." }, "shop", tailnet)).toBe(
      "https://shop.example.test",
    );
    expect(
      selfUrlOf(
        { domain: { name: "shop.example.test", aliases: ["www.example.test"] } },
        "shop",
        plain,
      ),
    ).toBe("https://shop.example.test");
    expect(selfUrlOf({}, "shop", tailnet)).toBe("https://shop.tailnet-1234.ts.net");
  });

  test("is none without a domain or a Service on a tailnet", () => {
    expect(selfUrlOf({ workersDev: false }, "shop", tailnet)).toBeUndefined();
    expect(selfUrlOf({}, "shop", plain)).toBeUndefined();
    expect(
      selfUrlOf({}, "shop", { tailscale: { enabled: true, magicDnsSuffix: null } }),
    ).toBeUndefined();
  });
});

describe("selfUrlRefusal", () => {
  const names = selfUrlNames(rows);

  test("allows a Worker with a URL of its own, or none bound", () => {
    expect(selfUrlRefusal(names, {}, tailnet)).toBeUndefined();
    expect(selfUrlRefusal(names, { domain: "shop.example.test" }, plain)).toBeUndefined();
    expect(selfUrlRefusal([], { workersDev: false }, plain)).toBeUndefined();
  });

  test("refuses a Worker with no URL of its own, naming the bindings and props", () => {
    expect(selfUrlRefusal(names, { workersDev: false }, tailnet)).toBe(
      "`Worker.URL` (VITE_PUBLIC_URL, WORKER_URL) needs a URL of the Worker's own; leave `workersDev` on or set a `domain`",
    );
    expect(selfUrlRefusal(names, {}, plain)).toBe(
      "`Worker.URL` (VITE_PUBLIC_URL, WORKER_URL) needs a URL of the Worker's own, and this Organism runs no Tailscale to give it a Service URL; set a `domain`",
    );
    expect(
      selfUrlRefusal(names, {}, { tailscale: { enabled: true, magicDnsSuffix: null } }),
    ).toContain("hasn't reported its MagicDNS suffix yet");
  });
});

describe("workerEnv with Worker.URL", () => {
  test("lowers each Worker.URL binding into a plain var holding the URL", () => {
    const env = workerEnv(
      { VITE_PUBLIC_URL: Cloudflare.Worker.URL, NAME: "shop" },
      rows,
      "https://shop.tailnet-1234.ts.net",
    );
    expect(envConfig(env)).toEqual({
      vars: {
        NAME: "shop",
        VITE_PUBLIC_URL: "https://shop.tailnet-1234.ts.net",
        WORKER_URL: "https://shop.tailnet-1234.ts.net",
      },
    });
  });

  test("leaves Worker.URL out while the URL isn't known", () => {
    expect(workerEnv({ VITE_PUBLIC_URL: Cloudflare.Worker.URL }, rows, undefined)).toEqual({
      plain: {},
      json: {},
      secrets: {},
    });
  });
});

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
