// The Entry wrapper's runtime. Its secret cache is per isolate, so these
// tests share one and run in order: before the fetch, then after it.
import { afterAll, describe, expect, test } from "bun:test";
import {
  envView,
  scheduledEntrypoint,
  tagConsole,
  wrapDurableObject,
  wrapWorker,
  wrapWorkflow,
} from "../../src/runtime.ts";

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

  test("answers an aliased binding by its own name and hides the safe name", () => {
    const backfill = { id: "backfill" };
    const env = envView({
      GREETING: "hi",
      __ORGANISM_WF_0123abcd: backfill,
      __ORGANISM_ALIASES: '{"Model.DomainBackfill":"__ORGANISM_WF_0123abcd"}',
    });
    expect(env["Model.DomainBackfill"]).toBe(backfill);
    expect("Model.DomainBackfill" in env).toBe(true);
    expect(env.__ORGANISM_WF_0123abcd).toBeUndefined();
    expect("__ORGANISM_WF_0123abcd" in env).toBe(false);
    expect(Object.keys(env).sort()).toEqual(["GREETING", "Model.DomainBackfill"]);
    expect({ ...env }).toEqual({ GREETING: "hi", "Model.DomainBackfill": backfill });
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

  test("builds a Workflow, whose constructor starts work reading a secret, once the secrets are fetched", async () => {
    // As Alchemy's Workflow bridge does: its constructor starts building the
    // Worker, whose Config reads a secret, and `run` awaits that build.
    class Flow {
      readonly build: Promise<unknown>;
      constructor(
        readonly ctx: unknown,
        readonly env: Record<string, unknown>,
      ) {
        this.build = Promise.resolve().then(() => env.API_KEY);
      }
      async run(event: unknown) {
        return [await this.build, event];
      }
    }
    const Wrapped = wrapWorkflow(Flow);
    // celld checks the class extends WorkflowEntrypoint by its prototype chain.
    expect(Object.getPrototypeOf(Wrapped)).toBe(Flow);
    expect(await new Wrapped({}, raw()).run("go")).toEqual(["s3cret", "go"]);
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

describe("the scheduled entrypoint", () => {
  // celld's WorkerEntrypoint, which keeps its ctx and env.
  class WorkerEntrypoint {
    constructor(
      readonly ctx: unknown,
      readonly env: unknown,
    ) {}
  }
  const event = { cron: "* * * * *", scheduledTime: 60_000 };

  test("runs an object handler's scheduled with its env and ctx", async () => {
    const seen: unknown[] = [];
    const Entry = scheduledEntrypoint(WorkerEntrypoint, {
      scheduled(controller: any, env: unknown, ctx: unknown) {
        seen.push(controller.cron, controller.scheduledTime, env, ctx);
      },
    });
    expect(await new Entry("ctx", { A: 1 }).run(event)).toEqual({ noRetry: false });
    expect(seen).toEqual(["* * * * *", 60_000, { A: 1 }, "ctx"]);
  });

  test("runs a class handler's scheduled on a new instance, reporting noRetry", async () => {
    const Entry = scheduledEntrypoint(
      WorkerEntrypoint,
      class extends WorkerEntrypoint {
        scheduled(controller: any) {
          controller.noRetry();
          expect(this.env).toEqual({ A: 1 });
        }
      },
    );
    expect(await new Entry("ctx", { A: 1 }).run(event)).toEqual({ noRetry: true });
  });

  test("reports a failing handler rather than throwing", async () => {
    const Entry = scheduledEntrypoint(WorkerEntrypoint, {
      scheduled() {
        throw new Error("boom");
      },
    });
    const outcome = await new Entry("ctx", {}).run(event);
    expect(outcome.noRetry).toBe(false);
    expect(outcome.error).toContain("boom");
  });
});

describe("the console tag", () => {
  // celld's console: each call is one `__log(level, message)`.
  const recording = () => {
    const calls: [string, ...unknown[]][] = [];
    const record =
      (level: string) =>
      (...args: unknown[]) =>
        calls.push([level, ...args]);
    const target = {
      debug: record("debug"),
      error: record("error"),
      info: record("info"),
      log: record("log"),
      warn: record("warn"),
      trace: record("trace"),
    };
    return { calls, target };
  };

  test("prefixes every console method's output with the Worker's tag", () => {
    const { calls, target } = recording();
    tagConsole(target, "shop-api");
    for (const level of ["debug", "error", "info", "log", "warn"] as const) {
      target[level](level, "message");
    }
    expect(calls).toEqual([
      ["debug", "[organism:shop-api] debug message"],
      ["error", "[organism:shop-api] error message"],
      ["info", "[organism:shop-api] info message"],
      ["log", "[organism:shop-api] log message"],
      ["warn", "[organism:shop-api] warn message"],
    ]);
  });

  test("tags each line of a multi-line message as its own call", () => {
    const { calls, target } = recording();
    tagConsole(target, "shop-api");
    target.error("first\nsecond\r\nthird");
    target.log("trailing\n");
    expect(calls).toEqual([
      ["error", "[organism:shop-api] first"],
      ["error", "[organism:shop-api] second"],
      ["error", "[organism:shop-api] third"],
      ["log", "[organism:shop-api] trailing"],
      ["log", "[organism:shop-api] "],
    ]);
  });

  test("formats arguments as celld does", () => {
    const { calls, target } = recording();
    tagConsole(target, "a");
    const circular: Record<string, unknown> = {};
    circular.self = circular;
    target.log("n", 1, { ok: true }, [1, "x"], undefined, null, 10n, circular);
    target.log();
    const error = new Error("boom");
    error.stack = "Error: boom\n    at handler (entry.js:1:1)";
    target.error("failed:", error);
    expect(calls).toEqual([
      ["log", '[organism:a] n 1 {"ok":true} [1,"x"]  null 10 [object Object]'],
      ["log", "[organism:a] "],
      ["error", "[organism:a] failed: Error: boom"],
      ["error", "[organism:a]     at handler (entry.js:1:1)"],
    ]);
  });

  test("leaves the other console methods alone", () => {
    const { calls, target } = recording();
    tagConsole(target, "a");
    target.trace("t");
    expect(calls).toEqual([["trace", "t"]]);
  });
});
