import { createRequire } from "node:module";
import { describe, expect, test } from "bun:test";
import * as Redacted from "effect/Redacted";
import type { BindingRow } from "../../src/bindings.ts";
import { envConfig, envRefusal, nativeBindings, secretsDigest, workerEnv } from "../../src/env.ts";

const row = (sid: string, data: Record<string, unknown>): BindingRow => ({ sid, data });

describe("workerEnv", () => {
  test("sorts values as the stock provider does", () => {
    expect(
      workerEnv(
        {
          GREETING: "hi",
          API_KEY: Redacted.make("s3cret"),
          FLAGS: { beta: true },
          LIMIT: 3,
        },
        [],
        undefined,
      ),
    ).toEqual({
      plain: { GREETING: "hi" },
      json: { FLAGS: { beta: true }, LIMIT: 3 },
      secrets: { API_KEY: "s3cret" },
    });
  });

  test("reads Redacted values from a workspace consumer's Effect instance", async () => {
    const consumer = createRequire(new URL("../../../console/package.json", import.meta.url));
    const consumerRedacted = await import(consumer.resolve("effect/Redacted"));
    expect(
      workerEnv({ TOKEN: consumerRedacted.make("shared-secret") }, [], undefined).secrets,
    ).toEqual({
      TOKEN: "shared-secret",
    });
  });

  test("reads env bindings and binding env, and skips names a binding has", () => {
    const env = workerEnv(
      { Cache: { namespaceId: "cache" }, NAME: "prop" },
      [
        row("Cache", { bindings: [{ type: "kv_namespace", name: "Cache", namespaceId: "cache" }] }),
        row("Key", { bindings: [{ type: "secret_text", name: "KEY", text: "k" }] }),
        row("Doc", { bindings: [{ type: "json", name: "DOC", json: [1, 2] }] }),
        row("Extra", { env: { NAME: "bound", HOOK: Redacted.make("h") } }),
      ],
      undefined,
    );
    expect(env).toEqual({
      plain: { NAME: "bound" },
      json: { DOC: [1, 2] },
      secrets: { KEY: "k", HOOK: "h" },
    });
  });
});

describe("envConfig", () => {
  test("leaves native bindings out of the Artifact", () => {
    const env = {
      plain: { GREETING: "hi" },
      json: { FLAGS: { beta: true } },
      secrets: { TOKEN: "synthetic" },
    };
    expect(envConfig(env)).toEqual({ vars: { GREETING: "hi" } });
    expect(nativeBindings(env)).toEqual({
      FLAGS: { type: "json", json: { beta: true } },
      TOKEN: { type: "secret_text", text: "synthetic" },
    });
    expect(envConfig({ plain: {}, json: {}, secrets: {} })).toEqual({});
  });
});

describe("native SecretKey bindings", () => {
  test("lowers the stock binding row to Commit, not the Artifact", () => {
    const env = workerEnv(
      undefined,
      [
        row("Signer", {
          bindings: [
            {
              type: "secret_key",
              name: "KEY",
              format: "raw",
              keyBase64: "c3ludGhldGljLWNhbmFyeQ==",
              algorithm: { name: "HMAC", hash: "SHA-256" },
              usages: ["sign"],
            },
          ],
        }),
      ],
      undefined,
    );
    expect(envRefusal(env)).toBeUndefined();
    expect(envConfig(env)).toEqual({});
    expect(nativeBindings(env)).toEqual({
      KEY: {
        type: "secret_key",
        keyBase64: "c3ludGhldGljLWNhbmFyeQ==",
        algorithm: { name: "HMAC", hash: "SHA-256" },
        usages: ["sign"],
      },
    });
  });

  test("refuses unsupported formats without repeating key material", () => {
    const env = workerEnv(
      undefined,
      [
        row("Signer", {
          bindings: [
            {
              type: "secret_key",
              name: "KEY",
              format: "spki",
              keyBase64: "canary",
              algorithm: { name: "RSA-PSS", hash: "SHA-256" },
              usages: ["verify"],
            },
          ],
        }),
      ],
      undefined,
    );
    expect(envRefusal(env)).toContain("raw or JWK");
    expect(envRefusal(env)).not.toContain("canary");
    expect(nativeBindings(env)).toEqual({});
  });
});

describe("envRefusal", () => {
  test("refuses reserved names", () => {
    expect(envRefusal({ plain: { __ORGANISM_X: "x" }, json: {}, secrets: {} })).toContain(
      "env name __ORGANISM_X starts with __ORGANISM_",
    );
    expect(envRefusal({ plain: { X: "x" }, json: {}, secrets: {} })).toBeUndefined();
  });
});

describe("secretsDigest", () => {
  test("follows names and values, not their order", () => {
    expect(secretsDigest({}, undefined)).toBeUndefined();
    expect(secretsDigest({ A: "1", B: "2" }, undefined)).toBe(
      secretsDigest({ B: "2", A: "1" }, undefined),
    );
    expect(secretsDigest({ A: "1" }, undefined)).not.toBe(secretsDigest({ A: "2" }, undefined));
  });

  test("is keyed by the stack and stage's digest key, when there is one", () => {
    const key = "11".repeat(32);
    const other = "22".repeat(32);
    expect(secretsDigest({}, key)).toBeUndefined();
    expect(secretsDigest({ A: "1" }, key)).toBe(secretsDigest({ A: "1" }, key));
    expect(secretsDigest({ A: "1" }, key)).not.toBe(secretsDigest({ A: "1" }, other));
    expect(secretsDigest({ A: "1" }, key)).not.toBe(secretsDigest({ A: "1" }, undefined));
    expect(secretsDigest({ A: "1" }, key)).not.toBe(secretsDigest({ A: "2" }, key));
  });
});
