import * as Cloudflare from "@alchemy.run/cloudflare";
import { expect, test } from "bun:test";
import * as ConfigProvider from "effect/ConfigProvider";
import * as Effect from "effect/Effect";
import * as FetchHttpClient from "effect/http/FetchHttpClient";
import { Organism } from "./organism.ts";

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
