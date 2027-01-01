import { expect, test } from "bun:test";
import * as Schema from "effect/Schema";
import { createServer } from "vite";
import { ServerMessage } from "./messages.ts";

type ServerMessage = typeof ServerMessage.Type;

const receive = (socket: WebSocket) =>
  new Promise<ServerMessage>((resolve, reject) => {
    const timeout = setTimeout(() => reject(new Error("fixture WebSocket timed out")), 5_000);
    socket.onmessage = (event) => {
      clearTimeout(timeout);
      resolve(Schema.decodeUnknownSync(ServerMessage)(JSON.parse(event.data)));
    };
    socket.onerror = () => {
      clearTimeout(timeout);
      reject(new Error("fixture connection failed"));
    };
  });

test("vite fixtures speak the production snapshot and logs protocol over WebSockets", async () => {
  const server = await createServer({
    configFile: new URL("../vite.config.ts", import.meta.url).pathname,
    root: new URL("..", import.meta.url).pathname,
    server: { host: "127.0.0.1", port: 0 },
  });
  let socket: WebSocket | undefined;
  try {
    await server.listen();
    const address = server.httpServer?.address();
    if (address === undefined || address === null || typeof address === "string")
      throw new Error("no dev server");
    socket = new WebSocket(`ws://127.0.0.1:${address.port}/api/live`);
    const message = await receive(socket);
    // Decoding already validated the frame against the message schema.
    if (message.type !== "snapshot") throw new Error("expected snapshot");
    const { workers } = message;
    expect(workers["store-4b7e"]?.workers.map((worker) => worker.role)).toEqual([
      "member",
      "member",
      "primary",
      "router",
    ]);
    expect(workers["jobs-2d9c"]?.workers.map((worker) => worker.role)).toEqual([
      "member",
      "primary",
    ]);
    const serialized = JSON.stringify(message);
    expect(serialized).not.toContain('"managedBy"');
    expect(serialized).not.toContain('"owner"');
    // Each Worker of a multi-Worker App shows its own lines and the Node's.
    for (const worker of ["store-api", "store-4b7e"]) {
      socket.send(JSON.stringify({ type: "subscribe", app: "store-4b7e", worker }));
      const logs = await receive(socket);
      if (logs.type !== "logs") throw new Error("expected logs");
      expect([logs.app, logs.worker, logs.replace]).toEqual(["store-4b7e", worker, true]);
      expect(new Set(logs.lines.map((line) => line.worker))).toEqual(new Set([worker, null]));
      expect(new Set(logs.lines.map((line) => line.level))).toContain("error");
    }
    socket.send(JSON.stringify({ type: "subscribe", app: "store-4b7e", worker: null }));
    const all = await receive(socket);
    if (all.type !== "logs") throw new Error("expected logs");
    expect(new Set(all.lines.map((line) => line.worker))).toEqual(
      new Set(["store-api", "store-email", "store-4b7e", null]),
    );
    const deploys = async (app: string) => {
      socket!.send(JSON.stringify({ type: "deploys", app }));
      const frame = await receive(socket!);
      if (frame.type !== "deploys") throw new Error("expected deploys");
      return frame;
    };
    socket.send(JSON.stringify({ type: "subscribe", app: null, worker: null }));
    expect((await deploys("scratch-e2b9")).deploys).toEqual([]);
    expect((await deploys("legacy-3310")).state).toBe("unsupported");
    const before = await deploys("sample");
    const entries = before.deploys;
    expect(entries.some((entry) => entry.recovered)).toBe(true);
    expect(entries.some((entry) => entry.source === undefined)).toBe(true);
    expect(entries.some((entry) => entry.source && !entry.source.repository)).toBe(true);
    expect(entries.some((entry) => entry.changed.length === 0)).toBe(true);
    expect(entries.some((entry) => entry.changed.some((worker) => worker.removed))).toBe(true);
    // One more deploy arrives while the page is open.
    const after = await receive(socket);
    if (after.type !== "deploys") throw new Error("expected deploys");
    // The entries before it are the same, so their rows stay.
    expect(after.deploys.slice(1)).toEqual([...entries]);
    const metrics = async (app: string, range = "24h") => {
      socket!.send(JSON.stringify({ type: "metrics", app, worker: null, range }));
      const frame = await receive(socket!);
      if (frame.type !== "metrics") throw new Error("expected metrics");
      return frame;
    };
    const sample = await metrics("sample");
    expect(sample.metrics?.total.count).toBeGreaterThan(0);
    expect(sample.metrics?.errorTypes?.map(({ name }) => name)).toContain("TypeError");
    expect(JSON.stringify(sample)).not.toContain("fixture-private-message");
    expect((await metrics("shop-1c2d")).metrics?.errorTypes).toBeNull();
    expect((await metrics("sample", "30d")).metrics?.total.count).toBeGreaterThan(0);
    expect((await metrics("store-4b7e", "7d")).state).toBe("no-range");
    expect((await metrics("legacy-3310")).state).toBe("unsupported");
    expect((await metrics("metrics-55d0")).state).toBe("failed");
  } finally {
    socket?.close();
    await server.close();
  }
}, 20_000);
