import * as Cloudflare from "@alchemy.run/cloudflare";
import { expect, test } from "bun:test";
import * as ConfigProvider from "effect/ConfigProvider";
import * as Effect from "effect/Effect";
import * as TestClock from "effect/testing/TestClock";
import * as FetchHttpClient from "effect/http/FetchHttpClient";
import { NO_RANGE, OVERSIZED } from "./metrics.ts";
import { MAX_METRICS_BYTES, Organism } from "./organism.ts";

test("the private API does not redirect or fall back to the configured URL", async () => {
  const visited: string[] = [];
  const server = Bun.serve({
    hostname: "127.0.0.1",
    port: 0,
    fetch(request) {
      const path = new URL(request.url).pathname;
      visited.push(path);
      return path === "/apps/missing/workers"
        ? Response.redirect(new URL("/gone", request.url))
        : new Response(null, { status: 404 });
    },
  });
  let privateCalls = 0;
  const request = (urls: Record<string, string>) =>
    Effect.runPromise(
      Effect.gen(function* () {
        const organism = yield* Organism;
        return yield* organism.workers("missing");
      }).pipe(
        Effect.provide(FetchHttpClient.layer),
        Effect.provideService(Cloudflare.Workers.WorkerEnvironment, {
          __ORGANISM_CONSOLE_API: {
            fetch(_input: unknown, init?: RequestInit) {
              privateCalls++;
              expect(init?.redirect).toBe("manual");
              return Promise.resolve(Response.redirect(new URL("/gone", server.url)));
            },
          },
        }),
        Effect.provideService(
          ConfigProvider.ConfigProvider,
          ConfigProvider.fromEnvRecord({ ...urls, ORGANISM_API_TOKEN: "fixture-bearer" }),
        ),
      ),
    );
  try {
    const url = server.url.origin;
    await expect(request({ ORGANISM_URL: url })).rejects.toThrow();
    expect(privateCalls).toBe(1);
    expect(visited).toEqual([]);

    // An explicit runtime URL keeps ordinary fetch behavior, including redirects.
    expect(await request({ ORGANISM_RUNTIME_URL: url })).toBeUndefined();
    expect(privateCalls).toBe(1);
    expect(visited).toEqual(["/apps/missing/workers", "/gone"]);
  } finally {
    server.stop(true);
  }
});

test("a read of metrics is given up 35 seconds after it is sent", async () => {
  const asked = Promise.withResolvers<void>();
  const server = Bun.serve({
    hostname: "127.0.0.1",
    port: 0,
    fetch() {
      asked.resolve();
      return new Promise<Response>(() => {});
    },
  });
  const read = Effect.gen(function* () {
    const organism = yield* Organism;
    let given = false;
    yield* organism
      .metrics("shop", "30d")
      .pipe(
        Effect.ignore,
        Effect.ensuring(Effect.sync(() => (given = true))),
        Effect.forkChild({ startImmediately: true }),
      );
    yield* Effect.promise(() => asked.promise);
    yield* TestClock.adjust("34 seconds");
    const early = given;
    yield* TestClock.adjust("1 second");
    return [early, given];
  });
  try {
    const given = await Effect.runPromise(
      read.pipe(
        Effect.provide(TestClock.layer()),
        Effect.provide(FetchHttpClient.layer),
        Effect.provideService(Cloudflare.Workers.WorkerEnvironment, {}),
        Effect.provideService(
          ConfigProvider.ConfigProvider,
          ConfigProvider.fromEnvRecord({
            ORGANISM_URL: server.url.origin,
            ORGANISM_API_TOKEN: "fixture-bearer",
          }),
        ),
        Effect.scoped,
      ),
    );
    expect(given).toEqual([false, true]);
  } finally {
    server.stop(true);
  }
});

test("metrics are read up to a size, and a 404 is an organismd without them", async () => {
  const visited: string[] = [];
  const server = Bun.serve({
    hostname: "127.0.0.1",
    port: 0,
    fetch(request) {
      const { pathname, search } = new URL(request.url);
      visited.push(pathname + search);
      if (pathname === "/apps/old/metrics") return new Response(null, { status: 404 });
      // From before the longer ranges.
      if (pathname === "/apps/early/metrics") return new Response(null, { status: 400 });
      if (pathname === "/apps/huge/metrics") {
        return new Response(new Uint8Array(MAX_METRICS_BYTES + 1));
      }
      return Response.json({ app: "shop" });
    },
  });
  const metrics = (app: string, range: "24h" | "7d" = "24h") =>
    Effect.runPromise(
      Effect.gen(function* () {
        const organism = yield* Organism;
        return yield* organism.metrics(app, range);
      }).pipe(
        Effect.provide(FetchHttpClient.layer),
        Effect.provideService(
          ConfigProvider.ConfigProvider,
          ConfigProvider.fromEnvRecord({
            ORGANISM_URL: server.url.origin,
            ORGANISM_API_TOKEN: "fixture-bearer",
          }),
        ),
      ),
    );
  try {
    expect(await metrics("shop")).toEqual({ app: "shop" });
    expect(await metrics("old")).toBeUndefined();
    expect(await metrics("huge")).toBe(OVERSIZED);
    expect(await metrics("early", "7d")).toBe(NO_RANGE);
    // A 400 for 24 hours, which every organismd with the route serves, is a failure.
    await expect(metrics("early")).rejects.toThrow();
    expect(visited[0]).toBe("/apps/shop/metrics?range=24h");
  } finally {
    server.stop(true);
  }
});
