import { afterAll, expect, test } from "bun:test";
import path from "node:path";
import * as Schema from "effect/Schema";
import { ServerMessage } from "../../../console/src/messages.ts";
import {
  DEPLOY_TIMEOUT,
  api,
  expectSuccess,
  fetchApp,
  nodeAddress,
  ORGANISM,
  stack,
  unique,
} from "./harness.ts";

// Fixed, since the runner names it in `sandbox.apiApps` so its Node may
// reach the API; each pass runs on an Organism of its own. The console
// Worker reads it, as its pinned name, from the CLI's environment.
const name = "console-live";
process.env.ORGANISM_CONSOLE_NAME = name;
const worker = path.resolve(import.meta.dirname, "../../../console/src/worker.ts");
const site = stack({
  "alchemy.run.ts": `
import * as Alchemy from "alchemy";
import * as Effect from "effect/Effect";
import * as Organism from ${JSON.stringify(ORGANISM)};
import Console from ${JSON.stringify(worker)};
export default Alchemy.Stack("ConsoleStreamTest", {
  providers: Organism.providers(), state: Organism.state(),
}, Effect.gen(function* () {
  const worker = yield* Console;
  return { name: Organism.attributesOf(worker).app };
}));
`,
});
afterAll(() => site.dispose(), DEPLOY_TIMEOUT);

// The API tokens the stack minted for itself: the console runs on one, never
// on the deploying one.
const minted = async (): Promise<{ id: string; role: string }[]> =>
  (await api("GET", "/api-tokens")).body.filter((token: { name: string }) =>
    token.name.startsWith("ConsoleStreamTest-ConsoleToken-"),
  );

const connect = async () => {
  const socket = new WebSocket(`ws://${await nodeAddress(name)}/api/live`);
  const messages: (typeof ServerMessage.Type)[] = [];
  let waiting: (() => void) | undefined;
  let failure: Error | undefined;
  socket.onmessage = (event) => {
    try {
      messages.push(Schema.decodeUnknownSync(ServerMessage)(JSON.parse(event.data)));
    } catch (error) {
      failure = error instanceof Error ? error : new Error(String(error));
    }
    waiting?.();
  };
  socket.onerror = () => {
    failure = new Error("console WebSocket failed");
    waiting?.();
  };
  const next = async (accept: (message: typeof ServerMessage.Type) => boolean) => {
    const controller = new AbortController();
    const timer = setTimeout(() => controller.abort(), 15_000);
    try {
      while (!controller.signal.aborted) {
        if (failure !== undefined) throw failure;
        const found = messages.find(accept);
        if (found !== undefined) return found;
        await new Promise<void>((resolve) => {
          const done = () => {
            controller.signal.removeEventListener("abort", done);
            resolve();
          };
          waiting = done;
          controller.signal.addEventListener("abort", done, { once: true });
        });
      }
      throw new Error("console snapshot timed out");
    } finally {
      clearTimeout(timer);
      waiting = undefined;
    }
  };
  return { socket, next };
};

test(
  "the console serves its SPA, and its Durable Object streams public snapshots and App changes, on its Node's port",
  async () => {
    expectSuccess("deploy console", await site.deploy());
    const [observer, ...others] = await minted();
    expect(observer?.role).toBe("observer");
    expect(others).toEqual([]);
    const kept = await api(
      "GET",
      `/state/stacks/ConsoleStreamTest/stages/${site.stage}/resources/ConsoleToken`,
    );
    const runtimeToken: string = kept.body.attr.value.__redacted__;
    expect(runtimeToken).toStartWith(`organism-api.${observer!.id}.`);
    // The deployed Worker holds the observer token alone.
    const deployed = await api(
      "GET",
      `/state/stacks/ConsoleStreamTest/stages/${site.stage}/resources/Console`,
    );
    expect(deployed.status).toBe(200);
    expect(JSON.stringify(deployed.body)).toContain(runtimeToken);
    expect(JSON.stringify(deployed.body)).not.toContain(process.env.ORGANISM_API_TOKEN!);
    expect((await fetchApp(name, "/api/live")).status).toBe(426);
    // The Worker serves the SPA it binds, deep links included.
    for (const route of ["/", "/apps/shop"]) {
      const page = await fetchApp(name, route);
      expect(page.status).toBe(200);
      expect(page.body).toContain('<div id="root"></div>');
    }
    // Browsers keep the hashed assets for good, and ask about the rest again.
    const address = `http://${await nodeAddress(name)}`;
    const cacheControl = async (route: string) => {
      const response = await fetch(`${address}${route}`);
      expect(response.status).toBe(200);
      await response.body?.cancel();
      return response.headers.get("cache-control");
    };
    const index = (await fetchApp(name, "/")).body;
    const assets = [...index.matchAll(/(?:src|href)="(\/assets\/[^"]+)"/g)].map(
      ([, route]) => route!,
    );
    expect(assets.some((route) => route.endsWith(".js"))).toBe(true);
    expect(assets.some((route) => route.endsWith(".css"))).toBe(true);
    for (const route of assets) {
      expect(await cacheControl(route)).toBe("public, max-age=31536000, immutable");
    }
    for (const route of ["/", "/apps/shop", "/favicon.svg"]) {
      expect(await cacheControl(route)).toBe("public, max-age=0, must-revalidate");
    }
    // A missing asset is no page: its URL must not keep the SPA's for a year,
    // nor may a browser that kept the page from before be told it is current.
    const ask = (route: string, tag?: string) =>
      fetch(`${address}${route}`, tag === undefined ? {} : { headers: { "if-none-match": tag } });
    const page = (await ask("/")).headers.get("etag")!;
    expect((await ask("/", page)).status).toBe(304);
    for (const tag of [undefined, page, `W/${page}`]) {
      const missing = await ask("/assets/missing-00000000.js", tag);
      expect(missing.status).toBe(404);
      expect(missing.headers.get("cache-control")).toBe("no-store");
    }
    // A real asset still answers that the browser's copy is current.
    for (const route of assets) {
      const tag = (await ask(route)).headers.get("etag")!;
      expect((await ask(route, tag)).status).toBe(304);
    }
    const other = unique("console-other");
    const first = await connect();
    const second = await connect();
    try {
      for (const client of [first, second]) {
        const message = await client.next((message) => message.type === "snapshot");
        if (message.type !== "snapshot") throw new Error("expected snapshot");
        expect(
          message.workers[name]?.workers.flatMap((each) => each.config.durableObjects ?? []),
        ).toContainEqual({ name: "ConsoleLive", class_name: "ConsoleLive" });
        const serialized = JSON.stringify(message);
        expect(serialized).not.toContain(process.env.ORGANISM_API_TOKEN!);
        expect(serialized).not.toContain(runtimeToken);
        expect(serialized).not.toContain('"managedBy"');
        expect(serialized).not.toContain('"owner"');
      }
      // Creating another App never restarts the console's Node.
      const created = await api("POST", "/apps", { name: other });
      expect(created.status).toBe(201);
      for (const client of [first, second]) {
        const message = await client.next(
          (message) =>
            message.type === "snapshot" &&
            message.status.apps.some((value) => value.name === other),
        );
        expect(message.type).toBe("snapshot");
      }
    } finally {
      first.socket.close();
      second.socket.close();
      await api("DELETE", `/apps/${other}`);
    }

    // A redeploy needs no token, keeps the first one and Commits nothing.
    const version = (await api("GET", `/apps/${name}`)).body.version;
    expectSuccess("redeploy console", await site.deploy());
    expect((await minted()).map((token) => token.id)).toEqual([observer!.id]);
    expect((await api("GET", `/apps/${name}`)).body.version).toBe(version);

    // Revoking the token rotates it at the next deploy.
    expect((await api("DELETE", `/api-tokens/${observer!.id}`)).status).toBe(204);
    expectSuccess("rotate the console's token", await site.deploy());
    const rotated = await minted();
    expect(rotated).toHaveLength(1);
    expect(rotated[0]!.id).not.toBe(observer!.id);
    const third = await connect();
    try {
      await third.next((message) => message.type === "snapshot");
    } finally {
      third.socket.close();
    }

    expectSuccess("destroy console", await site.destroy());
    expect(await minted()).toEqual([]);
  },
  DEPLOY_TIMEOUT,
);
