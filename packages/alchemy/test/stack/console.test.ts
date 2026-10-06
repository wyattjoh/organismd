import { afterAll, expect, test } from "bun:test";
import { mkdirSync } from "node:fs";
import path from "node:path";
import * as Schema from "effect/Schema";
import { ServerMessage } from "../../../console/src/messages.ts";
import { api, appFor, expectSuccess, ingress, ORGANISM, stack, unique } from "./harness.ts";

const DEPLOY_TIMEOUT = 240_000;
const host = `${unique("console-live")}.test`;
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
  const app = yield* Organism.App("ConsoleApp", {
    worker: yield* Console, hosts: [${JSON.stringify(host)}],
  });
  return { name: app.name };
}));
`,
});
mkdirSync(path.join(site.dir, "dist"));
site.write("dist/index.html", "console fixture");
afterAll(() => site.dispose(), DEPLOY_TIMEOUT);

const connect = () => {
  const socket = new WebSocket(`ws://${process.env.ORGANISM_TEST_INGRESS}/api/live`, {
    headers: { host },
  });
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
  "the console Durable Object streams public snapshots and App changes through Ingress",
  async () => {
    expectSuccess("deploy console", await site.deploy());
    expect((await ingress(host, "/api/live")).status).toBe(426);
    const app = await appFor(host);
    expect(app).toBeDefined();
    const first = connect();
    const second = connect();
    try {
      for (const client of [first, second]) {
        const message = await client.next((message) => message.type === "snapshot");
        if (message.type !== "snapshot") throw new Error("expected snapshot");
        expect(message.configs[app!.name]?.durableObjects).toContainEqual({
          name: "ConsoleLive",
          class_name: "ConsoleLive",
        });
        const serialized = JSON.stringify(message);
        expect(serialized).not.toContain(process.env.ORGANISM_API_TOKEN!);
        expect(serialized).not.toContain('"managedBy"');
        expect(serialized).not.toContain('"owner"');
      }
      const hosts = [host, `${unique("extra")}.test`];
      const changed = await api("PATCH", `/apps/${app!.name}`, { hosts });
      expect(changed.status).toBe(200);
      for (const client of [first, second]) {
        const message = await client.next(
          (message) =>
            message.type === "snapshot" &&
            message.status.apps.some(
              (value) => value.name === app!.name && value.hosts.length === 2,
            ),
        );
        expect(message.type).toBe("snapshot");
      }
    } finally {
      first.socket.close();
      second.socket.close();
    }
  },
  DEPLOY_TIMEOUT,
);
