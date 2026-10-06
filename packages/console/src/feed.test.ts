import { expect, test } from "bun:test";
import * as Schema from "effect/Schema";
import { createFeed, type Viewer } from "./feed.ts";
import { fixtureCommittedConfig, fixtureStatus } from "./fixture.ts";
import { ServerMessage } from "./messages.ts";

const harness = () => {
  const messages: string[] = [];
  const configs: string[] = [];
  const work: Promise<void>[] = [];
  let emit: ((raw: unknown) => Promise<void>) | undefined;
  let signal: AbortSignal | undefined;
  let watches = 0;
  let config = fixtureCommittedConfig;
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
      config: async (app) => {
        configs.push(app);
        return config(app);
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
    configs,
    emit: async (raw: unknown) => {
      if (emit === undefined) throw new Error("not watching");
      await emit(raw);
    },
    setConfig: (next: typeof config) => {
      config = next;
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

test("one stream broadcasts redacted status and configs, refreshing only changed Versions", async () => {
  const h = harness();
  const second: string[] = [];
  const viewer = { send: (message: string) => second.push(message), close: () => {} };
  h.feed.add(viewer);
  try {
    await h.emit(fixtureStatus);
    expect(h.watches).toBe(1);
    expect(second).toEqual(h.messages);
    const message = Schema.decodeUnknownSync(ServerMessage)(JSON.parse(h.messages[0]!));
    expect(message.type).toBe("snapshot");
    if (message.type !== "snapshot") throw new Error("expected snapshot");
    expect(message.status.apps.length).toBe(fixtureStatus.apps.length);
    for (const app of message.status.apps) {
      expect(app).not.toHaveProperty("env");
      expect(app).not.toHaveProperty("owner");
      expect(app).not.toHaveProperty("managedBy");
    }
    for (const value of Object.values(message.configs)) {
      if (value !== null) expect(Array.isArray(value.vars)).toBe(true);
    }
    const reads = h.configs.length;
    await h.emit(fixtureStatus);
    expect(h.configs).toHaveLength(reads);
    const app = fixtureStatus.apps.find((app) => app.version !== null)!;
    h.setConfig((name) => {
      const committed = fixtureCommittedConfig(name);
      return name === app.name && committed !== undefined
        ? { ...committed, version: "new-version" }
        : committed;
    });
    await h.emit({
      ...fixtureStatus,
      apps: fixtureStatus.apps.map((value) =>
        value.name === app.name ? { ...value, version: "new-version" } : value,
      ),
    });
    expect(h.configs).toHaveLength(reads + 1);
    await h.emit({ ...fixtureStatus, apps: [] });
    expect(JSON.parse(h.messages.at(-1)!).configs).toEqual({});
  } finally {
    h.feed.remove(viewer);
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

test("config collection rejects overtaken Versions instead of publishing mixed snapshots", async () => {
  const h = harness();
  h.setConfig((name) => {
    const config = fixtureCommittedConfig(name);
    return config === undefined ? undefined : { ...config, version: "different" };
  });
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
  h.setConfig(() => {
    throw new Error("Artifact was deleted");
  });
  try {
    await h.emit({ ...fixtureStatus, apps: [{ ...app, deleting: true }] });
    expect(h.configs).toEqual([]);
    expect(JSON.parse(h.messages.at(-1)!).configs[app.name]).toBeNull();
    h.setConfig(fixtureCommittedConfig);
    await h.emit({ ...fixtureStatus, apps: [app] });
    expect(h.configs).toEqual([app.name]);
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
      config: async (app) => fixtureCommittedConfig(app),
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
      config: async () => undefined,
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
