import { expect, test } from "bun:test";
import * as Schema from "effect/Schema";
import { createFeed, type Viewer } from "./feed.ts";
import { fixtureCommittedWorkers, fixtureStatus } from "./fixture.ts";
import { ServerMessage } from "./messages.ts";

const harness = () => {
  const messages: string[] = [];
  const lookups: string[] = [];
  const work: Promise<void>[] = [];
  let emit: ((raw: unknown) => Promise<void>) | undefined;
  let signal: AbortSignal | undefined;
  let watches = 0;
  let workers = fixtureCommittedWorkers;
  const feed = createFeed(
    {
      watch: (callback, active) => {
        watches++;
        emit = callback;
        signal = active;
        return new Promise<void>((resolve) =>
          active.addEventListener("abort", () => resolve(), { once: true }),
        );
      },
      workers: async (app) => {
        lookups.push(app);
        return workers(app);
      },
    },
    (promise) => work.push(promise),
    () => {},
  );
  const viewer: Viewer = { send: (message) => messages.push(message), close: () => {} };
  feed.add(viewer);
  return {
    feed,
    viewer,
    messages,
    lookups,
    emit: async (raw: unknown) => {
      if (emit === undefined) throw new Error("not watching");
      await emit(raw);
    },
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
      { role: "cohosted", script: "store-api", artifact: "a7a7a7a70b0b0b0b" },
      { role: "cohosted", script: "store-email", artifact: "e3e3e3e34f4f4f4f" },
      { role: "primary", script: "store-4b7e", alias: "store-web", artifact: "b5b5b5b56c6c6c6c" },
      { role: "router", script: "organism-router", artifact: "f00df00d12121212" },
    ]);
    const store = message.workers["store-4b7e"];
    expect(store?.workers.map((worker) => [worker.role, worker.script])).toEqual([
      ["cohosted", "store-api"],
      ["cohosted", "store-email"],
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

test("every Worker's service bindings, and the Primary Worker's alias, reach viewers", async () => {
  const h = harness();
  try {
    await h.emit(fixtureStatus);
    const message = decodeSnapshot(h.messages.at(-1)!);
    const listed = message.status.apps.find((app) => app.name === "store-4b7e")?.workers;
    expect(listed?.find((worker) => worker.role === "primary")).toEqual({
      role: "primary",
      script: "store-4b7e",
      alias: "store-web",
      artifact: "b5b5b5b56c6c6c6c",
    });
    const store = message.workers["store-4b7e"]!.workers;
    expect(store.find((worker) => worker.role === "primary")?.alias).toBe("store-web");
    expect(store.map(({ config }) => config.services)).toEqual([
      [{ binding: "EMAIL", service: "store-email", entrypoint: "Receipts" }],
      [],
      [{ binding: "API", service: "store-api" }],
      [
        { binding: "__ORGANISM_WORKER_0", service: "store-web" },
        { binding: "__ORGANISM_WORKER_1", service: "store-api" },
        {
          binding: "__ORGANISM_SCHEDULED_0",
          service: "store-email",
          entrypoint: "__OrganismScheduled",
        },
        {
          binding: "__ORGANISM_SCHEDULED_1",
          service: "store-web",
          entrypoint: "__OrganismScheduled",
        },
      ],
    ]);
    // A Worker without an alias carries none.
    expect(store.find((worker) => worker.role === "router")).not.toHaveProperty("alias");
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

test("a change to only a Co-hosted Worker's Artifact refetches its App", async () => {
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
