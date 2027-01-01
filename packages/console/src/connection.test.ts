import { expect, test } from "bun:test";
import type { ServerWebSocket } from "bun";
import { createConnection } from "./connection.ts";
import { LOG_LINES_KEPT, type LogLine } from "./messages.ts";

const snapshot = JSON.stringify({
  type: "snapshot",
  status: { id: "test", apps: [] },
  workers: {},
});

const deadline = <T>(promise: Promise<T>) => {
  let timer: ReturnType<typeof setTimeout>;
  return Promise.race([
    promise,
    new Promise<never>((_, reject) => {
      timer = setTimeout(() => reject(new Error("test timed out")), 3_000);
    }),
  ]).finally(() => clearTimeout(timer));
};

test("subscribers share one WebSocket, retain stale data, reconnect, and clean up", async () => {
  let accepted = Promise.withResolvers<ServerWebSocket<undefined>>();
  let opened = 0;
  const server = Bun.serve<undefined>({
    port: 0,
    fetch(request, server) {
      if (server.upgrade(request)) return;
      return new Response("upgrade required", { status: 426 });
    },
    websocket: {
      open(socket) {
        opened++;
        accepted.resolve(socket);
      },
      message() {},
    },
  });
  const connection = createConnection(() => new WebSocket(`ws://127.0.0.1:${server.port}`));
  let changed = Promise.withResolvers<void>();
  const unsubscribe = connection.subscribe(() => changed.resolve());
  const second = connection.subscribe(() => {});
  try {
    const socket = await deadline(accepted.promise);
    socket.send(snapshot);
    await deadline(changed.promise);
    expect(opened).toBe(1);
    expect(connection.getSnapshot().connected).toBe(true);
    expect(connection.getSnapshot().snapshot?.status.id).toBe("test");
    changed = Promise.withResolvers<void>();
    socket.send(JSON.stringify({ type: "error", message: "Couldn't reach Organism" }));
    await deadline(changed.promise);
    expect(connection.getSnapshot().connected).toBe(false);
    expect(connection.getSnapshot().snapshot?.status.id).toBe("test");
    expect(connection.getSnapshot().error?.message).toBe("Couldn't reach Organism");
    changed = Promise.withResolvers<void>();
    accepted = Promise.withResolvers<ServerWebSocket<undefined>>();
    socket.close();
    await deadline(changed.promise);
    const replacement = await deadline(accepted.promise);
    changed = Promise.withResolvers<void>();
    replacement.send(snapshot);
    await deadline(changed.promise);
    expect(opened).toBe(2);
    expect(connection.getSnapshot().connected).toBe(true);
    expect(connection.getSnapshot().error).toBeUndefined();
    changed = Promise.withResolvers<void>();
    replacement.send("not json");
    await deadline(changed.promise);
    expect(connection.getSnapshot().connected).toBe(false);
    expect(connection.getSnapshot().snapshot?.status.id).toBe("test");
  } finally {
    second();
    unsubscribe();
    await server.stop(true);
  }
  expect(connection.getSnapshot().connected).toBe(false);
}, 8_000);

const logLine = (message: string): LogLine => ({
  ts: 1_760_000_000_000,
  node: "blog.0",
  stream: "stdout",
  level: "log",
  worker: null,
  message,
});

test("following a Worker's logs subscribes on every connection and on each new selection", async () => {
  let accepted = Promise.withResolvers<ServerWebSocket<undefined>>();
  let received = Promise.withResolvers<string>();
  const server = Bun.serve<undefined>({
    port: 0,
    fetch(request, server) {
      if (server.upgrade(request)) return;
      return new Response("upgrade required", { status: 426 });
    },
    websocket: {
      open(socket) {
        accepted.resolve(socket);
      },
      message(_, message) {
        received.resolve(String(message));
      },
    },
  });
  const connection = createConnection(() => new WebSocket(`ws://127.0.0.1:${server.port}`));
  const unfollowApi = connection.followLogs({ app: "blog", worker: "blog-api" });
  let changed = Promise.withResolvers<void>();
  const unsubscribe = connection.subscribe(() => changed.resolve());
  const logs = () => connection.getSnapshot().logs;
  const frame = (worker: string | null, replace: boolean, message: string) =>
    JSON.stringify({ type: "logs", app: "blog", worker, replace, lines: [logLine(message)] });
  let unfollowPrimary = () => {};
  try {
    const socket = await deadline(accepted.promise);
    expect(JSON.parse(await deadline(received.promise))).toEqual({
      type: "subscribe",
      app: "blog",
      worker: "blog-api",
    });
    socket.send(frame("blog-api", true, "one"));
    await deadline(changed.promise);
    changed = Promise.withResolvers<void>();
    socket.send(frame("blog-api", false, "two"));
    await deadline(changed.promise);
    expect(logs()).toEqual({
      app: "blog",
      worker: "blog-api",
      offset: 0,
      lines: [logLine("one"), logLine("two")],
    });
    // Past the cap the oldest lines go, and `offset` counts them, so each
    // line keeps its position.
    changed = Promise.withResolvers<void>();
    const many = Array.from({ length: LOG_LINES_KEPT }, (_, n) => logLine(`many ${n}`));
    socket.send(
      JSON.stringify({
        type: "logs",
        app: "blog",
        worker: "blog-api",
        replace: false,
        lines: many,
      }),
    );
    await deadline(changed.promise);
    expect(logs()?.offset).toBe(2);
    expect(logs()?.lines[0]?.message).toBe("many 0");
    changed = Promise.withResolvers<void>();
    socket.send(frame("blog-api", true, "one"));
    await deadline(changed.promise);
    changed = Promise.withResolvers<void>();
    socket.send(frame("blog-api", false, "two"));
    await deadline(changed.promise);
    expect(logs()?.offset).toBe(0);
    // Lines for another selection, such as one since replaced, are ignored.
    changed = Promise.withResolvers<void>();
    socket.send(frame("blog", false, "x"));
    socket.send(
      JSON.stringify({ type: "logs", app: "jobs", worker: "blog-api", replace: false, lines: [] }),
    );
    socket.send(snapshot);
    await deadline(changed.promise);
    expect(logs()?.lines.map((line) => line.message)).toEqual(["one", "two"]);
    // Selecting another Worker subscribes again and drops the old lines.
    received = Promise.withResolvers<string>();
    unfollowPrimary = connection.followLogs({ app: "blog", worker: "blog" });
    expect(JSON.parse(await deadline(received.promise))).toEqual({
      type: "subscribe",
      app: "blog",
      worker: "blog",
    });
    expect(logs()).toBeUndefined();
    // The old selection's cleanup no longer unsubscribes the new one.
    unfollowApi();
    changed = Promise.withResolvers<void>();
    socket.send(frame("blog", true, "primary"));
    await deadline(changed.promise);
    expect(logs()?.lines.map((line) => line.message)).toEqual(["primary"]);
    // A new connection subscribes again.
    accepted = Promise.withResolvers<ServerWebSocket<undefined>>();
    received = Promise.withResolvers<string>();
    socket.close();
    const replacement = await deadline(accepted.promise);
    expect(JSON.parse(await deadline(received.promise))).toMatchObject({ worker: "blog" });
    received = Promise.withResolvers<string>();
    unfollowPrimary();
    expect(JSON.parse(await deadline(received.promise))).toEqual({
      type: "subscribe",
      app: null,
      worker: null,
    });
    expect(logs()).toBeUndefined();
    replacement.close();
  } finally {
    unfollowPrimary();
    unsubscribe();
    await server.stop(true);
  }
}, 8_000);

test("following an App's deploys subscribes on every connection and ignores other Apps", async () => {
  let accepted = Promise.withResolvers<ServerWebSocket<undefined>>();
  let received = Promise.withResolvers<string>();
  const server = Bun.serve<undefined>({
    port: 0,
    fetch(request, server) {
      if (server.upgrade(request)) return;
      return new Response("upgrade required", { status: 426 });
    },
    websocket: {
      open: (socket) => accepted.resolve(socket),
      message: (_, message) => received.resolve(String(message)),
    },
  });
  const connection = createConnection(() => new WebSocket(`ws://127.0.0.1:${server.port}`));
  let changed = Promise.withResolvers<void>();
  const unfollow = connection.followDeploys("blog");
  const unsubscribe = connection.subscribe(() => changed.resolve());
  const frame = (app: string) =>
    JSON.stringify({ type: "deploys", app, state: "ready", deploys: [] });
  try {
    const socket = await deadline(accepted.promise);
    const watch = { type: "deploys", app: "blog" };
    expect(JSON.parse(await deadline(received.promise))).toEqual(watch);
    changed = Promise.withResolvers<void>();
    socket.send(frame("shop"));
    socket.send(frame("blog"));
    await deadline(changed.promise);
    expect(connection.getSnapshot().deploys).toEqual({ app: "blog", state: "ready", deploys: [] });
    accepted = Promise.withResolvers<ServerWebSocket<undefined>>();
    received = Promise.withResolvers<string>();
    socket.close();
    const replacement = await deadline(accepted.promise);
    expect(JSON.parse(await deadline(received.promise))).toEqual(watch);
    received = Promise.withResolvers<string>();
    unfollow();
    expect(JSON.parse(await deadline(received.promise))).toEqual({ type: "deploys", app: null });
    expect(connection.getSnapshot().deploys).toBeUndefined();
    replacement.close();
  } finally {
    unsubscribe();
    await server.stop(true);
  }
}, 8_000);

test("following figures is counted, resent on every connection, and keeps them past a failure", async () => {
  let accepted = Promise.withResolvers<ServerWebSocket<undefined>>();
  const received: string[] = [];
  let arrived = Promise.withResolvers<void>();
  const server = Bun.serve<undefined>({
    port: 0,
    fetch(request, server) {
      if (server.upgrade(request)) return;
      return new Response("upgrade required", { status: 426 });
    },
    websocket: {
      open: (socket) => accepted.resolve(socket),
      message: (_, message) => {
        received.push(String(message));
        arrived.resolve();
      },
    },
  });
  const sent = async () => {
    await deadline(arrived.promise);
    arrived = Promise.withResolvers<void>();
    return JSON.parse(received.at(-1)!);
  };
  const connection = createConnection(() => new WebSocket(`ws://127.0.0.1:${server.port}`));
  const target = { app: "blog", worker: null, range: "24h" } as const;
  const first = connection.followMetrics(target);
  const second = connection.followMetrics(target);
  const deploys = connection.followDeploys("blog");
  const moreDeploys = connection.followDeploys("blog");
  let changed = Promise.withResolvers<void>();
  const unsubscribe = connection.subscribe(() => changed.resolve());
  const frame = (app: string, state: string) =>
    JSON.stringify({
      type: "metrics",
      ...target,
      app,
      state,
      metrics: null,
      readAt: null,
      stale: false,
    });
  try {
    const socket = await deadline(accepted.promise);
    await sent();
    while (received.length < 2) await sent();
    expect(received.map((message) => JSON.parse(message))).toContainEqual({
      type: "metrics",
      ...target,
    });
    changed = Promise.withResolvers<void>();
    socket.send(frame("shop", "failed"));
    socket.send(frame("blog", "unsupported"));
    await deadline(changed.promise);
    expect(connection.getSnapshot().metrics).toEqual({
      ...target,
      state: "unsupported",
      metrics: null,
      readAt: null,
      stale: false,
    });
    // A failed read after a reconnect leaves the figures shown, marked stale.
    changed = Promise.withResolvers<void>();
    socket.send(frame("blog", "ready"));
    await deadline(changed.promise);
    changed = Promise.withResolvers<void>();
    socket.send(frame("blog", "failed"));
    await deadline(changed.promise);
    expect(connection.getSnapshot().metrics).toMatchObject({ state: "ready", stale: true });
    changed = Promise.withResolvers<void>();
    socket.send(frame("blog", "waiting"));
    await deadline(changed.promise);
    expect(connection.getSnapshot().metrics).toMatchObject({ state: "ready", stale: true });
    // Neither is a snapshot.
    expect(connection.getSnapshot().snapshot).toBeUndefined();
    // One follower leaving, even twice, ends nothing for the other.
    const count = received.length;
    first();
    first();
    deploys();
    await Bun.sleep(50);
    expect(received).toHaveLength(count);
    expect(connection.getSnapshot().metrics).toBeDefined();
    changed = Promise.withResolvers<void>();
    socket.send(frame("blog", "ready"));
    await deadline(changed.promise);
    accepted = Promise.withResolvers<ServerWebSocket<undefined>>();
    received.length = 0;
    socket.close();
    const replacement = await deadline(accepted.promise);
    // Nothing refreshes the figures of a connection that went.
    expect(connection.getSnapshot().metrics).toMatchObject({ state: "ready", stale: true });
    while (received.length < 2) await sent();
    arrived = Promise.withResolvers<void>();
    second();
    expect(await sent()).toEqual({ type: "metrics", app: null, worker: null, range: "24h" });
    expect(connection.getSnapshot().metrics).toBeUndefined();
    moreDeploys();
    expect(await sent()).toEqual({ type: "deploys", app: null });
    replacement.close();
  } finally {
    unsubscribe();
    await server.stop(true);
  }
}, 8_000);
