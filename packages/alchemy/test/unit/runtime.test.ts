// The Entry wrapper's runtime. Its secret cache is per isolate, so these
// tests share one and run in order: before the fetch, then after it.
import { afterAll, describe, expect, test } from "bun:test";
import { envView, wrapDurableObject, wrapWorker } from "../../src/runtime.ts";

let fetches = 0;
const broker = Bun.serve({
  port: 0,
  hostname: "127.0.0.1",
  fetch: (request) => {
    fetches += 1;
    return request.headers.get("authorization") === "Bearer app-token"
      ? Response.json({ secrets: { API_KEY: "s3cret" } })
      : new Response("no", { status: 401 });
  },
});
afterAll(() => broker.stop(true));

const raw = () => ({
  GREETING: "hi",
  __ORGANISM_JSON_FLAGS: '{"beta":true}',
  __ORGANISM_SECRET_NAMES: '["API_KEY"]',
  __ORGANISM_SECRETS_URL: `http://127.0.0.1:${broker.port}/apps/shop/secrets`,
  __ORGANISM_SECRETS_TOKEN: "app-token",
});

class Counter {
  seen: unknown;
  constructor(
    readonly ctx: unknown,
    readonly env: Record<string, unknown>,
    read = false,
  ) {
    if (read) {
      this.seen = env.API_KEY;
    }
  }
  key() {
    return this.env.API_KEY;
  }
}

describe("the Entry wrapper", () => {
  test("parses json vars and hides organism's own", () => {
    const env = envView(raw());
    expect(env.GREETING).toBe("hi");
    expect(env.FLAGS).toEqual({ beta: true });
    expect(env.__ORGANISM_SECRETS_TOKEN).toBeUndefined();
    expect(Object.keys(env).sort()).toEqual(["API_KEY", "FLAGS", "GREETING"]);
    expect("API_KEY" in env).toBe(true);
  });

  test("refuses a secret read before the isolate fetched its secrets", () => {
    expect(() => envView(raw()).API_KEY).toThrow("before this isolate fetched its secrets");
  });

  test("gives a Durable Object constructor that reads a secret a clear error", () => {
    const Wrapped = wrapDurableObject(
      class extends Counter {
        constructor(ctx: unknown, env: Record<string, unknown>) {
          super(ctx, env, true);
        }
      },
      "Counter",
    );
    expect(() => new Wrapped({}, raw())).toThrow(
      "the constructor of Durable Object Counter read the secret API_KEY",
    );
  });

  test("fetches secrets once per isolate before handlers and methods run", async () => {
    const worker = wrapWorker({
      fetch: (_request: unknown, env: Record<string, unknown>) => [env.API_KEY, env.FLAGS],
    });
    const env = raw();
    expect(await worker.fetch({}, env)).toEqual(["s3cret", { beta: true }]);
    expect(await worker.fetch({}, env)).toEqual(["s3cret", { beta: true }]);

    const Wrapped = wrapDurableObject(Counter, "Counter");
    const counter = new Wrapped({}, env);
    expect(await counter.key()).toBe("s3cret");
    expect(fetches).toBe(1);
  });

  test("still refuses constructor reads once the secrets are cached", () => {
    const Wrapped = wrapDurableObject(
      class extends Counter {
        constructor(ctx: unknown, env: Record<string, unknown>) {
          super(ctx, env, true);
        }
      },
      "Counter",
    );
    expect(() => new Wrapped({}, raw())).toThrow("Durable Object Counter");
  });
});
