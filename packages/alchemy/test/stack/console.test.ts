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
// The console runs on an observer token of its own, never the deploying one.
let observer: string | undefined;
afterAll(async () => {
  await site.dispose();
  if (observer !== undefined) await api("DELETE", `/api-tokens/${observer}`);
}, DEPLOY_TIMEOUT);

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
    const minted = await api("POST", "/api-tokens", { name: "console", role: "observer" });
    expect(minted.status).toBe(201);
    observer = minted.body.id;
    const runtimeToken: string = minted.body.token;
    process.env.ORGANISM_RUNTIME_TOKEN = runtimeToken;
    expectSuccess("deploy console", await site.deploy());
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
  },
  DEPLOY_TIMEOUT,
);
