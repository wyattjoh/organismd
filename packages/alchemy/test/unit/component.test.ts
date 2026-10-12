import { describe, expect, test } from "bun:test";
import { hostnamesOf, hostnamesRefusal } from "../../src/component.ts";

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
