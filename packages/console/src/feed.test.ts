import { expect, test } from "bun:test";
import * as Schema from "effect/Schema";
import {
  createFeed,
  MAX_LOG_FOLLOWS,
  MAX_METRICS_FOLLOWS,
  MAX_METRICS_READS,
  type Viewer,
} from "./feed.ts";
import { NO_RANGE, OVERSIZED } from "./metrics.ts";
import { fixtureCommittedWorkers, fixtureStatus } from "./fixture.ts";
import { LOG_BYTES_KEPT, ServerMessage, type LogLine } from "./messages.ts";

type Follow = {
  app: string;
  worker: string | null;
  open: () => void;
  onLines: (raw: readonly unknown[]) => void;
  signal: AbortSignal;
  end: (outcome?: "ended" | "gone") => void;
};

type Read = {
  app: string;
  signal: AbortSignal;
  answer: (body: unknown) => void;
  fail: (error: Error) => void;
};

type Measure = Read & { range: string };

const harness = (metricsEveryMs = 60_000) => {
  const messages: string[] = [];
  const lookups: string[] = [];
  const work: Promise<void>[] = [];
  let emit: ((raw: unknown) => Promise<void>) | undefined;
  let signal: AbortSignal | undefined;
  let watches = 0;
  let endWatch: (() => void) | undefined;
  let workers = fixtureCommittedWorkers;
  // Every upstream history read, newest last.
  const reads: Read[] = [];
  // Every upstream metrics read, newest last.
  const measures: Measure[] = [];
  // Every upstream log stream opened, newest last.
  const follows: Follow[] = [];
  const feed = createFeed(
    {
      watch: (callback, active) => {
        watches++;
        emit = callback;
        signal = active;
        return new Promise<void>((resolve) => {
          endWatch = resolve;
          active.addEventListener("abort", () => resolve(), { once: true });
        });
      },
      workers: async (app) => {
        lookups.push(app);
        return workers(app);
      },
      deploys: (app, active) => {
        const answer = Promise.withResolvers<unknown>();
        active.addEventListener("abort", () => answer.resolve(undefined), { once: true });
        reads.push({ app, signal: active, answer: answer.resolve, fail: answer.reject });
        return answer.promise;
      },
      metrics: (app, range, active) => {
        const answer = Promise.withResolvers<unknown>();
        active.addEventListener("abort", () => answer.resolve(undefined), { once: true });
        measures.push({ app, range, signal: active, answer: answer.resolve, fail: answer.reject });
        return answer.promise;
      },
      logs: ({ app, worker }, { onOpen, onLines }, active) => {
        const ended = Promise.withResolvers<"ended" | "gone">();
        active.addEventListener("abort", () => ended.resolve("ended"), { once: true });
        const end = (outcome: "ended" | "gone" = "ended") => ended.resolve(outcome);
        follows.push({ app, worker, open: onOpen, onLines, signal: active, end });
        return ended.promise;
      },
    },
    (promise) => work.push(promise),
    () => {},
    { metricsEveryMs },
  );
  const viewer: Viewer = { send: (message) => messages.push(message), close: () => {} };
  feed.add(viewer);
  return {
    feed,
    viewer,
    messages,
    lookups,
    follows,
    reads,
    measures,
    work,
    emit: async (raw: unknown) => {
      if (emit === undefined) throw new Error("not watching");
      await emit(raw);
    },
    // organismd going away, as when it restarts.
    dropStream: () => endWatch!(),
    setWorkers: (next: typeof workers) => {
      workers = next;
    },
    get watches() {
      return watches;
    },
    get aborted() {
      return signal?.aborted;
    },
    stop: async () => {
      feed.remove(viewer);
      await Promise.all(work);
    },
  };
};

const decodeSnapshot = (message: string) => {
  const decoded = Schema.decodeUnknownSync(ServerMessage)(JSON.parse(message));
  if (decoded.type !== "snapshot") throw new Error("expected snapshot");
  return decoded;
};

// The fixture with `script`, a Worker of the App `name`, moved to
// `artifact`, both in the status the stream reports and in the Workers
// organismd answers.
const replaceArtifact = (name: string, script: string, artifact: string) => {
  const swap = <T extends { script: string; artifact: string }>(workers: readonly T[]) =>
    workers.map((worker) => (worker.script === script ? { ...worker, artifact } : worker));
  return {
    status: {
      ...fixtureStatus,
      apps: fixtureStatus.apps.map((app) =>
        app.name === name ? { ...app, workers: swap(app.workers) } : app,
      ),
    },
    workers: (app: string) => {
      const committed = fixtureCommittedWorkers(app);
      if (app !== name || committed === undefined) return committed;
      return { ...committed, workers: swap(committed.workers) };
    },
  };
};

test("one stream broadcasts redacted status and every Worker's config", async () => {
  const h = harness();
  const second: string[] = [];
  const viewer = { send: (message: string) => second.push(message), close: () => {} };
  h.feed.add(viewer);
  try {
    await h.emit(fixtureStatus);
    expect(h.watches).toBe(1);
    expect(second).toEqual(h.messages);
    const message = decodeSnapshot(h.messages[0]!);
    expect(message.status.apps.length).toBe(fixtureStatus.apps.length);
    for (const app of message.status.apps) {
      expect(app).not.toHaveProperty("env");
      expect(app).not.toHaveProperty("owner");
      expect(app).not.toHaveProperty("managedBy");
    }
    expect(message.status.apps.find((app) => app.name === "store-4b7e")?.workers).toEqual([
      {
        role: "member",
        script: "store-api",
        artifact: "a7a7a7a70b0b0b0b",
        service: { url: "https://store-api.example.ts.net" },
      },
      { role: "member", script: "store-email", artifact: "e3e3e3e34f4f4f4f" },
      {
        role: "primary",
        script: "store-4b7e",
        artifact: "b5b5b5b56c6c6c6c",
        service: { url: "https://store-4b7e.example.ts.net" },
        public: { hostnames: ["store.example"] },
      },
      { role: "router", script: "organism-router", artifact: "f00df00d12121212" },
    ]);
    const store = message.workers["store-4b7e"];
    expect(store?.workers.map((worker) => [worker.role, worker.script])).toEqual([
      ["member", "store-api"],
      ["member", "store-email"],
      ["primary", "store-4b7e"],
      ["router", "organism-router"],
    ]);
    expect(store?.workers[1]?.config.r2).toEqual([
      { binding: "TEMPLATES", resource: "store-email-templates" },
    ]);
    expect(message.workers["blog-91be"]?.workers.map((worker) => worker.role)).toEqual(["primary"]);
    expect(message.workers["scratch-e2b9"]).toBeNull();
    await h.emit({ ...fixtureStatus, apps: [] });
    expect(JSON.parse(h.messages.at(-1)!).workers).toEqual({});
  } finally {
    h.feed.remove(viewer);
    await h.stop();
  }
});

test("every Worker's service bindings reach viewers", async () => {
  const h = harness();
  try {
    await h.emit(fixtureStatus);
    const message = decodeSnapshot(h.messages.at(-1)!);
    const listed = message.status.apps.find((app) => app.name === "store-4b7e")?.workers;
    expect(listed?.find((worker) => worker.role === "primary")).toEqual({
      role: "primary",
      script: "store-4b7e",
      artifact: "b5b5b5b56c6c6c6c",
      service: { url: "https://store-4b7e.example.ts.net" },
      public: { hostnames: ["store.example"] },
    });
    const store = message.workers["store-4b7e"]!.workers;
    expect(store.map(({ config }) => config.services)).toEqual([
      [{ binding: "EMAIL", service: "store-email", entrypoint: "Receipts" }],
      [],
      [{ binding: "API", service: "store-api" }],
      [
        { binding: "__ORGANISM_WORKER_0", service: "store-4b7e" },
        { binding: "__ORGANISM_WORKER_1", service: "store-api" },
        {
          binding: "__ORGANISM_SCHEDULED_0",
          service: "store-email",
          entrypoint: "__OrganismScheduled",
        },
        {
          binding: "__ORGANISM_SCHEDULED_1",
          service: "store-4b7e",
          entrypoint: "__OrganismScheduled",
        },
      ],
    ]);
  } finally {
    await h.stop();
  }
});

test("an unchanged Worker list is never refetched, even when its Version changes", async () => {
  const h = harness();
  try {
    await h.emit(fixtureStatus);
    const reads = h.lookups.length;
    await h.emit(fixtureStatus);
    expect(h.lookups).toHaveLength(reads);
    await h.emit({
      ...fixtureStatus,
      apps: fixtureStatus.apps.map((app) =>
        app.name === "store-4b7e" ? { ...app, version: "v0e0e0e0e" } : app,
      ),
    });
    expect(h.lookups).toHaveLength(reads);
  } finally {
    await h.stop();
  }
});

test("a change to only a member's Artifact refetches its App", async () => {
  const h = harness();
  try {
    await h.emit(fixtureStatus);
    const reads = h.lookups.length;
    const changed = replaceArtifact("store-4b7e", "store-email", "e4e4e4e45f5f5f5f");
    h.setWorkers(changed.workers);
    await h.emit(changed.status);
    expect(h.lookups.slice(reads)).toEqual(["store-4b7e"]);
    const store = decodeSnapshot(h.messages.at(-1)!).workers["store-4b7e"];
    expect(store?.workers.find((worker) => worker.script === "store-email")?.artifact).toBe(
      "e4e4e4e45f5f5f5f",
    );
  } finally {
    await h.stop();
  }
});

test("secrets and reserved vars stay redacted on every Worker", async () => {
  const h = harness();
  try {
    await h.emit(fixtureStatus);
    const frame = h.messages.at(-1)!;
    const store = decodeSnapshot(frame).workers["store-4b7e"]!.workers;
    expect(store.map(({ config }) => config.vars)).toEqual([
      [],
      ["FROM_ADDRESS"],
      ["PUBLIC_URL"],
      [],
    ]);
    expect(store.map(({ config }) => config.json)).toEqual([[], [], ["FLAGS"], []]);
    expect(store.map(({ config }) => config.secrets)).toEqual([
      ["STRIPE_SECRET_KEY"],
      ["SMTP_PASSWORD"],
      [],
      [],
    ]);
    // No Worker's var values, the router's routes among them, reach viewers.
    for (const value of ["orders@store.example", "https://store.example", "beta", "scheduled"]) {
      expect(frame).not.toContain(value);
    }
  } finally {
    await h.stop();
  }
});

test("late viewers receive the latest snapshot and the last disconnect cancels upstream", async () => {
  const h = harness();
  await h.emit(fixtureStatus);
  const messages: string[] = [];
  const late = { send: (message: string) => messages.push(message), close: () => {} };
  h.feed.add(late);
  expect(messages).toEqual([h.messages.at(-1)!]);
  h.feed.remove(late);
  expect(h.aborted).toBe(false);
  await h.stop();
  expect(h.aborted).toBe(true);
});

test("a broken viewer cannot prevent delivery to peers", async () => {
  const h = harness();
  let closed = false;
  h.feed.add({
    send: () => {
      throw new Error("broken");
    },
    close: () => {
      closed = true;
    },
  });
  try {
    await h.emit(fixtureStatus);
    expect(closed).toBe(true);
    expect(h.messages).toHaveLength(1);
  } finally {
    await h.stop();
  }
});

test("config collection rejects a Worker list that changed instead of publishing mixed snapshots", async () => {
  const h = harness();
  h.setWorkers(replaceArtifact("store-4b7e", "store-api", "0a0a0a0a1b1b1b1b").workers);
  try {
    await expect(h.emit(fixtureStatus)).rejects.toThrow("App changed");
    expect(h.messages).toEqual([]);
  } finally {
    await h.stop();
  }
});

test("deleting Apps remain visible even after their Artifacts are removed", async () => {
  const h = harness();
  const app = fixtureStatus.apps.find((app) => app.version !== null && !app.deleting)!;
  h.setWorkers(() => {
    throw new Error("Artifact was deleted");
  });
  try {
    await h.emit({ ...fixtureStatus, apps: [{ ...app, deleting: true }] });
    expect(h.lookups).toEqual([]);
    expect(JSON.parse(h.messages.at(-1)!).workers[app.name]).toBeNull();
    h.setWorkers(fixtureCommittedWorkers);
    await h.emit({ ...fixtureStatus, apps: [app] });
    expect(h.lookups).toEqual([app.name]);
  } finally {
    await h.stop();
  }
});

test("upstream reconnects resynchronize viewers instead of replaying stale snapshots", async () => {
  const failed = Promise.withResolvers<void>();
  const recovered = Promise.withResolvers<void>();
  const work: Promise<void>[] = [];
  let watches = 0;
  const feed = createFeed(
    {
      watch: async (onStatus, signal) => {
        watches++;
        await onStatus(fixtureStatus);
        if (watches === 1) throw new Error("upstream disconnected");
        recovered.resolve();
        await new Promise<void>((resolve) =>
          signal.addEventListener("abort", () => resolve(), { once: true }),
        );
      },
      workers: async (app) => fixtureCommittedWorkers(app),
      deploys: async () => undefined,
      metrics: async () => undefined,
      logs: async () => "ended" as const,
    },
    (promise) => work.push(promise),
    () => {},
  );
  const viewer = {
    send: (message: string) => {
      if (JSON.parse(message).type === "error") failed.resolve();
    },
    close: () => {},
  };
  const lateMessages: string[] = [];
  const late = { send: (message: string) => lateMessages.push(message), close: () => {} };
  feed.add(viewer);
  try {
    await failed.promise;
    feed.add(late);
    expect(lateMessages).toEqual([]);
    await recovered.promise;
    expect(watches).toBe(2);
    expect(JSON.parse(lateMessages[0]!).type).toBe("snapshot");
  } finally {
    feed.remove(late);
    feed.remove(viewer);
    await Promise.all(work);
  }
}, 5_000);

test("upstream errors expose no address, credentials or raw failure to viewers", async () => {
  const messages: string[] = [];
  let work: Promise<void> | undefined;
  const feed = createFeed(
    {
      watch: async () => {
        throw new Error("http://private-daemon token=secret");
      },
      workers: async () => undefined,
      logs: async () => "ended" as const,
      deploys: async () => undefined,
      metrics: async () => undefined,
    },
    (promise) => {
      work = promise;
    },
    () => {},
  );
  const viewer = { send: (message: string) => messages.push(message), close: () => {} };
  feed.add(viewer);
  await Promise.resolve();
  expect(messages).toEqual([JSON.stringify({ type: "error", message: "Couldn't reach Organism" })]);
  feed.remove(viewer);
  await work;
});

const line = (
  message: string,
  level: LogLine["level"] = "log",
  worker: string | null = null,
): LogLine => ({
  ts: 1_760_000_000_000,
  node: "blog-91be.0",
  stream: "stdout",
  level,
  worker,
  message,
});

const logFrames = (messages: readonly string[]) =>
  messages.flatMap((message) => {
    const decoded = Schema.decodeUnknownSync(ServerMessage)(JSON.parse(message));
    return decoded.type === "logs" ? [decoded] : [];
  });

test("an App's log stream opens on its first subscriber and closes after its last", async () => {
  const h = harness();
  await h.emit(fixtureStatus);
  const messages: string[] = [];
  const second = { send: (message: string) => messages.push(message), close: () => {} };
  h.feed.add(second);
  try {
    h.feed.subscribe(h.viewer, { app: "blog-91be", worker: null });
    expect(h.follows.map((follow) => follow.app)).toEqual(["blog-91be"]);
    h.follows[0]!.onLines([line("first"), line("broke", "error")]);
    // A later subscriber shares the stream and starts from the lines so far.
    h.feed.subscribe(second, { app: "blog-91be", worker: null });
    expect(h.follows).toHaveLength(1);
    expect(logFrames(messages)).toEqual([
      {
        type: "logs",
        app: "blog-91be",
        worker: null,
        replace: true,
        lines: [line("first"), line("broke", "error")],
      },
    ]);
    h.follows[0]!.onLines([line("second")]);
    for (const received of [h.messages, messages]) {
      expect(logFrames(received).at(-1)).toEqual({
        type: "logs",
        app: "blog-91be",
        worker: null,
        replace: false,
        lines: [line("second")],
      });
    }
    h.feed.subscribe(h.viewer, null);
    expect(h.follows[0]!.signal.aborted).toBe(false);
    h.feed.remove(second);
    expect(h.follows[0]!.signal.aborted).toBe(true);
  } finally {
    h.feed.remove(second);
    await h.stop();
  }
});

test("switching Apps moves a viewer's only log stream, and leaving closes it", async () => {
  const h = harness();
  await h.emit(fixtureStatus);
  try {
    h.feed.subscribe(h.viewer, { app: "blog-91be", worker: null });
    h.feed.subscribe(h.viewer, { app: "jobs-2d9c", worker: null });
    expect(h.follows.map((follow) => [follow.app, follow.signal.aborted])).toEqual([
      ["blog-91be", true],
      ["jobs-2d9c", false],
    ]);
    // Lines of an App the viewer left reach nobody.
    const before = h.messages.length;
    h.follows[0]!.onLines([line("late")]);
    expect(h.messages).toHaveLength(before);
    h.feed.remove(h.viewer);
    expect(h.follows[1]!.signal.aborted).toBe(true);
  } finally {
    await h.stop();
  }
});

test("log lines are validated and a reconnected stream starts the view over", async () => {
  const h = harness();
  await h.emit(fixtureStatus);
  try {
    h.feed.subscribe(h.viewer, { app: "blog-91be", worker: null });
    h.follows[0]!.onLines([line("kept"), { message: "not a line" }, { ...line("extra"), env: 1 }]);
    expect(logFrames(h.messages).at(-1)?.lines).toEqual([line("kept"), line("extra")]);
    expect(h.messages.at(-1)).not.toContain('"env"');
    // The upstream ends; the feed reconnects after its backoff, and starts
    // the view over only once the stream is open again.
    h.follows[0]!.open();
    h.follows[0]!.end();
    await Bun.sleep(1_100);
    expect(h.follows).toHaveLength(2);
    expect(logFrames(h.messages).at(-1)?.replace).toBe(false);
    h.follows[1]!.open();
    expect(logFrames(h.messages).at(-1)).toEqual({
      type: "logs",
      app: "blog-91be",
      worker: null,
      replace: true,
      lines: [],
    });
  } finally {
    await h.stop();
  }
}, 5_000);

test("selecting another Worker resubscribes and closes the old Worker's stream", async () => {
  const h = harness();
  await h.emit(fixtureStatus);
  const peer: string[] = [];
  const other = { send: (message: string) => peer.push(message), close: () => {} };
  h.feed.add(other);
  try {
    h.feed.subscribe(h.viewer, { app: "store-4b7e", worker: "store-4b7e" });
    h.feed.subscribe(other, { app: "store-4b7e", worker: "store-api" });
    // Each Worker of an App is its own upstream stream.
    expect(h.follows.map((follow) => [follow.app, follow.worker])).toEqual([
      ["store-4b7e", "store-4b7e"],
      ["store-4b7e", "store-api"],
    ]);
    h.follows[1]!.onLines([line("api says", "log", "store-api"), line("node says")]);
    expect(logFrames(peer).at(-1)).toEqual({
      type: "logs",
      app: "store-4b7e",
      worker: "store-api",
      replace: false,
      lines: [line("api says", "log", "store-api"), line("node says")],
    });
    // The first viewer moves to the member: the primary Worker's stream closes, and it
    // joins the member's, starting from its lines so far.
    h.feed.subscribe(h.viewer, { app: "store-4b7e", worker: "store-api" });
    expect(h.follows.map((follow) => follow.signal.aborted)).toEqual([true, false]);
    expect(h.follows).toHaveLength(2);
    expect(logFrames(h.messages).at(-1)).toEqual({
      type: "logs",
      app: "store-4b7e",
      worker: "store-api",
      replace: true,
      lines: [line("api says", "log", "store-api"), line("node says")],
    });
    h.feed.remove(other);
    h.feed.subscribe(h.viewer, null);
    expect(h.follows.every((follow) => follow.signal.aborted)).toBe(true);
  } finally {
    h.feed.remove(other);
    await h.stop();
  }
});

test("a stream whose App or Worker is gone stops without starting the view over", async () => {
  const h = harness();
  await h.emit(fixtureStatus);
  try {
    h.feed.subscribe(h.viewer, { app: "blog-91be", worker: "blog-91be" });
    h.follows[0]!.open();
    h.follows[0]!.onLines([line("last words")]);
    const before = h.messages.length;
    h.follows[0]!.end("gone");
    await Bun.sleep(1_100);
    // No retry, and the viewer keeps what it saw.
    expect(h.follows).toHaveLength(1);
    expect(h.messages).toHaveLength(before);
    // Subscribing again, say once the App is back, starts a new stream.
    h.feed.subscribe(h.viewer, { app: "blog-91be", worker: "blog-91be" });
    expect(h.follows).toHaveLength(2);
    expect(logFrames(h.messages).at(-1)?.lines).toEqual([]);
  } finally {
    await h.stop();
  }
}, 5_000);

test("a failing stream retries without starting the view over each time", async () => {
  const frames: string[] = [];
  const work: Promise<void>[] = [];
  let attempts = 0;
  const feed = createFeed(
    {
      watch: async (onStatus, active) => {
        await onStatus(fixtureStatus);
        await new Promise<void>((resolve) =>
          active.addEventListener("abort", () => resolve(), { once: true }),
        );
      },
      workers: async (app) => fixtureCommittedWorkers(app),
      deploys: async () => undefined,
      metrics: async () => undefined,
      logs: async () => {
        attempts++;
        throw new Error("upstream unreachable");
      },
    },
    (promise) => work.push(promise),
    () => {},
  );
  const viewer = { send: (message: string) => frames.push(message), close: () => {} };
  feed.add(viewer);
  try {
    await Bun.sleep(10);
    feed.subscribe(viewer, { app: "blog-91be", worker: null });
    await Bun.sleep(1_100);
    expect(attempts).toBe(2);
    expect(logFrames(frames)).toHaveLength(1);
  } finally {
    feed.remove(viewer);
    await Promise.all(work);
  }
}, 5_000);

test("the lines kept for late viewers stay within the byte cap", async () => {
  const h = harness();
  await h.emit(fixtureStatus);
  const late: string[] = [];
  const viewer = { send: (message: string) => late.push(message), close: () => {} };
  h.feed.add(viewer);
  try {
    h.feed.subscribe(h.viewer, { app: "blog-91be", worker: null });
    const big = "x".repeat(8 * 1024);
    h.follows[0]!.onLines(Array.from({ length: 200 }, (_, n) => line(`${n}${big}`)));
    h.feed.subscribe(viewer, { app: "blog-91be", worker: null });
    const kept = logFrames(late).at(-1)!.lines;
    const bytes = kept.reduce((total, line) => total + line.message.length, 0);
    expect(bytes).toBeLessThanOrEqual(LOG_BYTES_KEPT);
    expect(kept.length).toBeGreaterThan(100);
    expect(kept.at(-1)?.message.startsWith("199")).toBe(true);
  } finally {
    h.feed.remove(viewer);
    await h.stop();
  }
});

test("a subscription waits for a snapshot, then must name one of its Apps and Workers", async () => {
  const h = harness();
  try {
    // Before the first snapshot nothing is known, so the subscription waits.
    h.feed.subscribe(h.viewer, { app: "store-4b7e", worker: "store-api" });
    expect(h.follows).toHaveLength(0);
    await h.emit(fixtureStatus);
    expect(h.follows.map((follow) => [follow.app, follow.worker])).toEqual([
      ["store-4b7e", "store-api"],
    ]);
    // An App or Worker the snapshot lacks is refused, and leaves the viewer
    // following nothing.
    for (const target of [
      { app: "nowhere", worker: null },
      { app: "store-4b7e", worker: "nowhere" },
      { app: "blog-91be", worker: "store-api" },
    ]) {
      h.feed.subscribe(h.viewer, target);
      expect(h.follows).toHaveLength(1);
      expect(h.follows[0]!.signal.aborted).toBe(true);
    }
  } finally {
    await h.stop();
  }
});

test("the feed follows at most MAX_LOG_FOLLOWS targets at once", async () => {
  const h = harness();
  await h.emit(fixtureStatus);
  const targets = fixtureStatus.apps.flatMap((app) => [
    { app: app.name, worker: null },
    ...app.workers.map((worker) => ({ app: app.name, worker: worker.script })),
  ]);
  expect(targets.length).toBeGreaterThan(MAX_LOG_FOLLOWS);
  const viewers = targets.map(() => ({ send: () => {}, close: () => {} }));
  try {
    targets.forEach((target, index) => {
      h.feed.add(viewers[index]!);
      h.feed.subscribe(viewers[index]!, target);
    });
    expect(h.follows).toHaveLength(MAX_LOG_FOLLOWS);
    // One closing makes room for another.
    h.feed.remove(viewers[0]!);
    h.feed.subscribe(viewers.at(-1)!, targets.at(-1)!);
    expect(h.follows).toHaveLength(MAX_LOG_FOLLOWS + 1);
    expect(h.follows.filter((follow) => !follow.signal.aborted)).toHaveLength(MAX_LOG_FOLLOWS);
  } finally {
    for (const viewer of viewers) h.feed.remove(viewer);
    await h.stop();
  }
});

const upstream = (app: string, version = "v2", extra: Record<string, unknown> = {}) => ({
  app,
  deploys: [
    {
      time: 1_790_000_000_000,
      generation: 4,
      version,
      stack: "private-stack",
      stage: "prod",
      workers: [
        { script: "store-api", role: "member", artifact: "private-artifact" },
        { script: "organism-router", role: "router", artifact: "private-artifact" },
      ],
      changed: ["store-api", "store-email", "organism-router"],
      source: { commit: "a".repeat(40), repository: "https://code.example/o/r" },
      vars: { TOKEN: "private-value" },
      ...extra,
    },
  ],
});

const deployFrames = (messages: readonly string[]) =>
  messages.flatMap((message) => {
    const decoded = Schema.decodeUnknownSync(ServerMessage)(JSON.parse(message));
    return decoded.type === "deploys" ? [decoded] : [];
  });

const generation = (name: string, lastDeployGeneration: number) => ({
  ...fixtureStatus,
  apps: fixtureStatus.apps.map((app) =>
    app.name === name ? { ...app, lastDeployGeneration } : app,
  ),
});

test("an App's history is read once for all its viewers, only they get it, without private fields", async () => {
  const h = harness();
  const second: string[] = [];
  const other: string[] = [];
  const viewer = { send: (message: string) => second.push(message), close: () => {} };
  const bystander = { send: (message: string) => other.push(message), close: () => {} };
  await h.emit(fixtureStatus);
  h.feed.add(viewer);
  h.feed.add(bystander);
  try {
    h.feed.watchDeploys(h.viewer, "store-4b7e");
    h.feed.watchDeploys(viewer, "store-4b7e");
    expect(h.reads.map((read) => read.app)).toEqual(["store-4b7e"]);
    h.reads[0]!.answer(upstream("store-4b7e"));
    await Bun.sleep(10);
    const [frame] = deployFrames(h.messages);
    expect(frame).toEqual({
      type: "deploys",
      app: "store-4b7e",
      state: "ready",
      deploys: [
        {
          time: 1_790_000_000_000,
          version: "v2",
          stage: "prod",
          changed: [
            { script: "store-api", removed: false },
            { script: "store-email", removed: true },
          ],
          recovered: false,
          source: { commit: "a".repeat(40), repository: "https://code.example/o/r" },
        },
      ],
    });
    expect(deployFrames(second)).toEqual([frame!]);
    expect(deployFrames(other)).toEqual([]);
    expect(h.messages.join()).not.toContain("private-");
    // A late viewer gets what was read, without another read.
    h.feed.watchDeploys(bystander, "store-4b7e");
    expect(deployFrames(other)).toEqual([frame!]);
    expect(h.reads).toHaveLength(1);
  } finally {
    h.feed.remove(viewer);
    h.feed.remove(bystander);
    await h.stop();
  }
});

test("a repository that could hold a credential or script never reaches viewers", async () => {
  const h = harness();
  await h.emit(fixtureStatus);
  try {
    for (const [index, repository] of [
      "javascript:alert(1)",
      "http://code.example/o/r",
      "https://user:secret@code.example/o/r",
    ].entries()) {
      h.feed.watchDeploys(h.viewer, null);
      h.feed.watchDeploys(h.viewer, "blog-91be");
      h.reads[index]!.answer(
        upstream("blog-91be", "v2", { source: { commit: "b".repeat(40), repository } }),
      );
      await Bun.sleep(10);
      expect(deployFrames(h.messages).at(-1)?.deploys[0]?.source).toEqual({
        commit: "b".repeat(40),
      });
    }
  } finally {
    await h.stop();
  }
});

test("a history is read again when lastDeployGeneration moves, and only then", async () => {
  const h = harness();
  await h.emit(generation("blog-91be", 1));
  try {
    h.feed.watchDeploys(h.viewer, "blog-91be");
    h.reads[0]!.answer(upstream("blog-91be", "v1"));
    await Bun.sleep(10);
    await h.emit(generation("blog-91be", 1));
    expect(h.reads).toHaveLength(1);
    await h.emit(generation("blog-91be", 2));
    expect(h.reads).toHaveLength(2);
    h.reads[1]!.answer(upstream("blog-91be", "v2"));
    await Bun.sleep(10);
    expect(deployFrames(h.messages).at(-1)?.deploys[0]?.version).toBe("v2");
    expect(h.messages.join()).not.toContain("lastDeployGeneration");
  } finally {
    await h.stop();
  }
});

test("without lastDeployGeneration, a new Version or Artifact reads the history again", async () => {
  const h = harness();
  await h.emit(fixtureStatus);
  try {
    h.feed.watchDeploys(h.viewer, "store-4b7e");
    await h.emit(fixtureStatus);
    expect(h.reads).toHaveLength(1);
    await h.emit({
      ...fixtureStatus,
      apps: fixtureStatus.apps.map((app) =>
        app.name === "store-4b7e" ? { ...app, version: "v0e0e0e0e" } : app,
      ),
    });
    expect(h.reads).toHaveLength(2);
    expect(h.reads[0]!.signal.aborted).toBe(true);
    const changed = replaceArtifact("store-4b7e", "store-email", "e4e4e4e45f5f5f5f");
    h.setWorkers(changed.workers);
    await h.emit(changed.status);
    expect(h.reads).toHaveLength(3);
  } finally {
    await h.stop();
  }
});

test("a history waits for a snapshot and must name one of its Apps", async () => {
  const h = harness();
  try {
    h.feed.watchDeploys(h.viewer, "blog-91be");
    expect(h.reads).toHaveLength(0);
    await h.emit(fixtureStatus);
    expect(h.reads.map((read) => read.app)).toEqual(["blog-91be"]);
    h.feed.watchDeploys(h.viewer, "nowhere");
    expect(h.reads).toHaveLength(1);
    expect(h.reads[0]!.signal.aborted).toBe(true);
    // An App that goes takes its read with it.
    h.feed.watchDeploys(h.viewer, "blog-91be");
    await h.emit({ ...fixtureStatus, apps: [] });
    expect(h.reads[1]!.signal.aborted).toBe(true);
  } finally {
    await h.stop();
  }
});

test("the last viewer to leave stops the read", async () => {
  const h = harness();
  await h.emit(fixtureStatus);
  h.feed.watchDeploys(h.viewer, "blog-91be");
  await h.stop();
  expect(h.reads[0]!.signal.aborted).toBe(true);
});

test("an organismd without the route gives an empty, unsupported history", async () => {
  const h = harness();
  await h.emit(fixtureStatus);
  try {
    h.feed.watchDeploys(h.viewer, "blog-91be");
    h.reads[0]!.answer(undefined);
    await Bun.sleep(10);
    expect(deployFrames(h.messages)).toEqual([
      { type: "deploys", app: "blog-91be", state: "unsupported", deploys: [] },
    ]);
  } finally {
    await h.stop();
  }
});

test("a failed read says so without upstream text, retries, and leaves the rest running", async () => {
  const h = harness();
  await h.emit(fixtureStatus);
  try {
    h.feed.watchDeploys(h.viewer, "blog-91be");
    h.reads[0]!.fail(new Error("http://10.0.0.4:7777 refused"));
    await Bun.sleep(1_100);
    expect(h.reads).toHaveLength(2);
    h.reads[1]!.answer({ app: "another", deploys: [] });
    await Bun.sleep(10);
    expect(deployFrames(h.messages)).toEqual([
      { type: "deploys", app: "blog-91be", state: "failed", deploys: [] },
    ]);
    expect(h.messages.join()).not.toContain("10.0.0.4");
    await h.emit(fixtureStatus);
    expect(JSON.parse(h.messages.at(-1)!).type).toBe("snapshot");
    await Bun.sleep(2_000);
    h.reads[2]!.answer(upstream("blog-91be"));
    await Bun.sleep(10);
    expect(deployFrames(h.messages).at(-1)?.state).toBe("ready");
  } finally {
    await h.stop();
  }
}, 8_000);

test("an entry longer than viewers are sent is cut, not the history lost", async () => {
  const h = harness();
  await h.emit(fixtureStatus);
  try {
    h.feed.watchDeploys(h.viewer, "blog-91be");
    const changed = Array.from({ length: 200 }, (_, n) => `worker-${n}`);
    h.reads[0]!.answer(upstream("blog-91be", "v2", { stage: "s".repeat(300), changed }));
    await Bun.sleep(10);
    const [entry] = deployFrames(h.messages).at(-1)!.deploys;
    expect(entry?.stage).toHaveLength(128);
    expect(entry?.changed).toHaveLength(128);
  } finally {
    await h.stop();
  }
});

// organismd's answer for `app`, with one minute of one Worker ending now.
const measured = (app: string, count = 3) => {
  const end = Date.now();
  return {
    app,
    range: "24h",
    end,
    recording: true,
    histogram: { scale: 3, unit: "us" },
    dropped: { batches: 0, exporter: false },
    env: { TOKEN: "private-value" },
    errors: {
      types: [{ type: "TypeError", count: 2, message: "private-value" }],
      messages: [{ type: "TypeError", message: "private-value", count: 2 }],
    },
    series: ["store-api", "store-email"].map((worker) => ({
      worker,
      version: "v1",
      points: [{ t: end - 60_000, count, secret: "private-value" }],
    })),
    instances: [],
  };
};

const metricsFrames = (messages: readonly string[]) =>
  messages.flatMap((message) => {
    const decoded = Schema.decodeUnknownSync(ServerMessage)(JSON.parse(message));
    return decoded.type === "metrics" ? [decoded] : [];
  });

const all = { app: "store-4b7e", worker: null, range: "24h" } as const;
const api = { ...all, worker: "store-api" } as const;

const recorder = () => {
  const messages: string[] = [];
  return { messages, send: (message: string) => messages.push(message), close: () => {} };
};

test("figures are read once per App and range, and reduced to each viewer's Worker", async () => {
  const h = harness();
  const second = recorder();
  const bystander = recorder();
  await h.emit(fixtureStatus);
  h.feed.add(second);
  h.feed.add(bystander);
  try {
    h.feed.watchMetrics(h.viewer, all);
    h.feed.watchMetrics(second, api);
    expect(h.measures.map(({ app, range }) => [app, range])).toEqual([["store-4b7e", "24h"]]);
    h.measures[0]!.answer(measured("store-4b7e"));
    await Bun.sleep(10);
    expect(metricsFrames(h.messages)[0]?.metrics?.total.count).toBe(6);
    expect(metricsFrames(second.messages)[0]?.metrics?.total.count).toBe(3);
    expect(metricsFrames(second.messages)[0]?.worker).toBe("store-api");
    expect(metricsFrames(bystander.messages)).toEqual([]);
    expect(metricsFrames(second.messages)[0]?.metrics?.errorTypes).toEqual([
      { name: "TypeError", count: 2 },
    ]);
    // Neither organismd's messages nor anything else it sent reaches a frame.
    expect([...h.messages, ...second.messages].join()).not.toContain("private-");
    // Another Worker, and a late viewer, get what was read without a read.
    h.feed.watchMetrics(h.viewer, api);
    h.feed.watchMetrics(bystander, all);
    expect(metricsFrames(h.messages).at(-1)?.metrics?.total.count).toBe(3);
    expect(metricsFrames(bystander.messages)[0]?.metrics?.total.count).toBe(6);
    expect(h.measures).toHaveLength(1);
    // Another range is another read.
    h.feed.watchMetrics(bystander, { ...all, range: "7d" });
    expect(h.measures.map(({ range }) => range)).toEqual(["24h", "7d"]);
    expect(h.measures[0]!.signal.aborted).toBe(false);
  } finally {
    h.feed.remove(second);
    h.feed.remove(bystander);
    await h.stop();
  }
});

test("figures are read again while watched, and a failed read keeps the last", async () => {
  const h = harness(20);
  await h.emit(fixtureStatus);
  try {
    h.feed.watchMetrics(h.viewer, all);
    h.measures[0]!.answer(measured("store-4b7e"));
    await Bun.sleep(60);
    expect(h.measures).toHaveLength(2);
    h.measures[1]!.fail(new Error("http://10.0.0.4:7777 refused"));
    await Bun.sleep(1_100);
    // The last figures are sent once more, marked with when they were read.
    const [fresh, stale] = metricsFrames(h.messages);
    expect(metricsFrames(h.messages)).toHaveLength(2);
    expect(fresh).toMatchObject({ state: "ready", stale: false });
    expect(stale).toEqual({ ...fresh!, stale: true });
    expect(h.messages.join()).not.toContain("10.0.0.4");
    expect(h.measures).toHaveLength(3);
    h.measures[2]!.answer(measured("store-4b7e", 5));
    await Bun.sleep(10);
    expect(metricsFrames(h.messages).at(-1)?.metrics?.total.count).toBe(10);
    expect(metricsFrames(h.messages).at(-1)?.stale).toBe(false);
    h.feed.watchMetrics(h.viewer, null);
    const reads = h.measures.length;
    await Bun.sleep(60);
    expect(h.measures).toHaveLength(reads);
  } finally {
    await h.stop();
  }
}, 8_000);

test("a first read that fails says only that, and an older organismd is unsupported", async () => {
  const h = harness();
  await h.emit(fixtureStatus);
  try {
    h.feed.watchMetrics(h.viewer, all);
    h.measures[0]!.fail(new Error("http://10.0.0.4:7777 refused"));
    await Bun.sleep(10);
    expect(metricsFrames(h.messages)).toEqual([
      { type: "metrics", ...all, state: "failed", metrics: null, readAt: null, stale: false },
    ]);
    expect(h.messages.join()).not.toContain("10.0.0.4");
    h.feed.watchMetrics(h.viewer, { ...all, app: "blog-91be" });
    h.measures[1]!.answer(undefined);
    await Bun.sleep(10);
    expect(metricsFrames(h.messages).at(-1)).toMatchObject({
      app: "blog-91be",
      state: "unsupported",
      metrics: null,
    });
  } finally {
    await h.stop();
  }
});

test("figures wait for a snapshot, name one of its Apps, and stop when no one watches", async () => {
  const h = harness();
  try {
    h.feed.watchMetrics(h.viewer, all);
    expect(h.measures).toHaveLength(0);
    await h.emit(fixtureStatus);
    expect(h.measures).toHaveLength(1);
    h.feed.watchMetrics(h.viewer, { ...all, app: "nowhere" });
    expect(h.measures).toHaveLength(1);
    expect(h.measures[0]!.signal.aborted).toBe(true);
    // An App that goes takes its read with it.
    h.feed.watchMetrics(h.viewer, all);
    await Bun.sleep(5);
    await h.emit({ ...fixtureStatus, apps: [] });
    expect(h.measures[1]!.signal.aborted).toBe(true);
    await h.emit(fixtureStatus);
    h.feed.watchMetrics(h.viewer, all);
  } finally {
    await h.stop();
  }
  expect(h.measures[2]!.signal.aborted).toBe(true);
});

test("at most MAX_METRICS_READS answers are read at once, and the rest wait their turn", async () => {
  const h = harness();
  await h.emit(fixtureStatus);
  const apps = fixtureStatus.apps.slice(0, MAX_METRICS_READS + 3).map(({ name }) => name);
  const viewers = apps.map((app) => {
    const viewer = recorder();
    h.feed.add(viewer);
    h.feed.watchMetrics(viewer, { ...all, app });
    return viewer;
  });
  try {
    expect(h.measures.map(({ app }) => app)).toEqual(apps.slice(0, MAX_METRICS_READS));
    // One that leaves while it waits is never read.
    h.feed.remove(viewers[MAX_METRICS_READS]!);
    h.measures[0]!.answer(measured(apps[0]!));
    await Bun.sleep(10);
    expect(h.measures.map(({ app }) => app)).toEqual([
      ...apps.slice(0, MAX_METRICS_READS),
      apps[MAX_METRICS_READS + 1]!,
    ]);
    // A failed read makes room too.
    h.measures[1]!.fail(new Error("refused"));
    await Bun.sleep(10);
    expect(h.measures.map(({ app }) => app)).toEqual([
      ...apps.slice(0, MAX_METRICS_READS),
      apps[MAX_METRICS_READS + 1]!,
      apps[MAX_METRICS_READS + 2]!,
    ]);
  } finally {
    for (const viewer of viewers) h.feed.remove(viewer);
    await h.stop();
  }
});

test("reads of 24 hours go before longer ones that asked first", async () => {
  const h = harness();
  await h.emit(fixtureStatus);
  const ranges = ["24h", "30d", "7d", "24h"] as const;
  const viewers = ranges.map((range, i) => {
    const viewer = recorder();
    h.feed.add(viewer);
    h.feed.watchMetrics(viewer, { ...all, app: fixtureStatus.apps[i]!.name, range });
    return viewer;
  });
  try {
    for (let i = 0; i < ranges.length; i++) {
      h.measures[i]!.answer(measured(h.measures[i]!.app));
      await Bun.sleep(10);
    }
    expect(h.measures.map(({ range }) => range)).toEqual(["24h", "24h", "30d", "7d"]);
  } finally {
    for (const viewer of viewers) h.feed.remove(viewer);
    await h.stop();
  }
});

const watching = (h: ReturnType<typeof harness>, ranges: readonly ("24h" | "7d" | "30d")[]) =>
  ranges.map((range, i) => {
    const viewer = recorder();
    h.feed.add(viewer);
    h.feed.watchMetrics(viewer, { ...all, app: fixtureStatus.apps[i]!.name, range });
    return viewer;
  });

test("only two reads of 24 hours go ahead of a longer one that waits", async () => {
  const h = harness();
  await h.emit(fixtureStatus);
  const ranges = ["24h", "30d", "24h", "24h", "24h"] as const;
  const viewers = watching(h, ranges);
  try {
    for (let i = 0; i < ranges.length; i++) {
      h.measures[i]!.answer(measured(h.measures[i]!.app));
      await Bun.sleep(10);
    }
    expect(h.measures.map(({ range }) => range)).toEqual(["24h", "24h", "24h", "30d", "24h"]);
  } finally {
    for (const viewer of viewers) h.feed.remove(viewer);
    await h.stop();
  }
});

test("a viewer waiting its turn behind reads that keep failing is told they failed", async () => {
  const h = harness();
  await h.emit(fixtureStatus);
  const viewers = watching(h, ["24h", "24h", "24h"]);
  const states = () => metricsFrames(viewers[2]!.messages).map(({ state }) => state);
  try {
    h.measures[0]!.fail(new Error("refused"));
    await Bun.sleep(10);
    expect(states()).toEqual([]);
    h.measures[1]!.fail(new Error("refused"));
    await Bun.sleep(10);
    expect(states()).toEqual(["failed"]);
    h.measures[2]!.answer(measured(h.measures[2]!.app));
    await Bun.sleep(10);
    expect(states()).toEqual(["failed", "ready"]);
  } finally {
    for (const viewer of viewers) h.feed.remove(viewer);
    await h.stop();
  }
});

test("figures are read again, one at a time, once organismd is back", async () => {
  const h = harness();
  await h.emit(fixtureStatus);
  const viewers = watching(h, ["24h", "24h"]);
  const answer = async (i: number) => {
    h.measures[i]!.answer(measured(h.measures[i]!.app));
    await Bun.sleep(10);
  };
  try {
    await answer(0);
    await answer(1);
    expect(h.measures).toHaveLength(2);
    h.dropStream();
    // Longer than the first wait before reconnecting.
    await Bun.sleep(1_100);
    expect(h.watches).toBe(2);
    expect(h.measures).toHaveLength(2);
    await h.emit(fixtureStatus);
    await Bun.sleep(10);
    expect(h.measures).toHaveLength(3);
    await answer(2);
    expect(h.measures).toHaveLength(4);
    await answer(3);
    // Nothing more until the next turn, a later snapshot notwithstanding.
    await h.emit(fixtureStatus);
    await Bun.sleep(10);
    expect(h.measures).toHaveLength(4);
  } finally {
    for (const viewer of viewers) h.feed.remove(viewer);
    await h.stop();
  }
}, 8_000);

test("past MAX_METRICS_FOLLOWS a viewer is told it waits, until another read ends", async () => {
  const h = harness();
  await h.emit(fixtureStatus);
  const apps = fixtureStatus.apps.slice(0, MAX_METRICS_FOLLOWS + 1).map(({ name }) => name);
  const viewers = apps.map((app) => {
    const viewer = recorder();
    h.feed.add(viewer);
    h.feed.watchMetrics(viewer, { ...all, app });
    return viewer;
  });
  const answerAll = async () => {
    for (let i = 0; i < h.measures.length; i++) {
      h.measures[i]!.answer(measured(h.measures[i]!.app));
      await Bun.sleep(5);
    }
  };
  try {
    await answerAll();
    expect(h.measures).toHaveLength(MAX_METRICS_FOLLOWS);
    const waiting = viewers.at(-1)!;
    expect(metricsFrames(waiting.messages).map(({ state }) => state)).toEqual(["waiting"]);
    h.feed.remove(viewers[0]!);
    await answerAll();
    expect(h.measures).toHaveLength(MAX_METRICS_FOLLOWS + 1);
    expect(metricsFrames(waiting.messages).map(({ state }) => state)).toEqual(["waiting", "ready"]);
  } finally {
    for (const viewer of viewers) h.feed.remove(viewer);
    await h.stop();
  }
});

test("an organismd from before the range says so, to those who asked for it", async () => {
  const h = harness(20);
  await h.emit(fixtureStatus);
  try {
    h.feed.watchMetrics(h.viewer, { ...all, range: "7d" });
    h.measures[0]!.answer(NO_RANGE);
    await Bun.sleep(10);
    const [frame] = metricsFrames(h.messages);
    expect([frame?.range, frame?.state, frame?.metrics]).toEqual(["7d", "no-range", null]);
  } finally {
    await h.stop();
  }
});

test("an answer too long to read is said to be, and figures from before are dropped", async () => {
  const h = harness(20);
  await h.emit(fixtureStatus);
  try {
    h.feed.watchMetrics(h.viewer, all);
    h.measures[0]!.answer(measured("store-4b7e"));
    await Bun.sleep(60);
    h.measures[1]!.answer(OVERSIZED);
    await Bun.sleep(10);
    expect(metricsFrames(h.messages).map(({ state }) => state)).toEqual(["ready", "oversized"]);
  } finally {
    await h.stop();
  }
});
