import { expect, test } from "bun:test";
import * as Effect from "effect/Effect";
import { publicAppWorkers } from "./api.ts";
import { ConfigState } from "./data.ts";
import { fixtureCommittedWorkers } from "./fixture.ts";
import { logTarget, LogsView } from "./logs-panel.ts";
import type { LogLine } from "./messages.ts";
import { renderView, sent } from "./render.test-util.ts";
import { shortName } from "./worker-picker.ts";

const line = (
  message: string,
  level: LogLine["level"],
  worker: string | null = "blog-91be",
): LogLine => ({
  ts: Date.UTC(2026, 9, 14, 18, 30, 5, 120),
  node: "blog-91be.0",
  stream: "stdout",
  level,
  worker,
  message,
});

const view = (lines: readonly LogLine[] | undefined, following = true) =>
  renderView((h) =>
    LogsView(h, {
      logs: lines === undefined ? null : { lines, offset: 0 },
      following,
      onScroll: () => sent,
    }),
  );

const text = (markup: string) =>
  markup
    .replace(/<[^>]+>/g, " ")
    .replace(/\s+/g, " ")
    .trim();

test("the Logs panel shows each line's time, Node and message, and how far back they go", async () => {
  const markup = await view([line("listening", "log"), line("it broke", "error")]);
  expect(text(markup)).toBe(
    "18:30:05.120 blog-91be.0 Log listening 18:30:05.120 blog-91be.0 Error it broke Logs since Oct 14, 18:30:05 UTC",
  );
});

test("the Logs panel says when it has no lines to show", async () => {
  expect(text(await view(undefined))).toBe("Connecting to logs…");
  expect(text(await view([]))).toBe("No log lines yet.");
});

test("the Logs panel labels the lines no Worker printed as the Node's", async () => {
  const markup = await view([
    line("listening", "log"),
    line("organism: node exited", "error", null),
  ]);
  expect(text(markup)).toBe(
    "18:30:05.120 blog-91be.0 Log listening 18:30:05.120 blog-91be.0 Error Node organism: node exited Logs since Oct 14, 18:30:05 UTC",
  );
});

test("lines from every Worker name the one that printed them", async () => {
  const markup = await renderView((h) =>
    LogsView(h, {
      logs: {
        lines: [
          line("listening", "log", "shop-mailer-prod-p3rr66xq2k"),
          line("node exited", "error", null),
        ],
        offset: 0,
      },
      following: true,
      source: (script) => shortName("shop", { role: "member", script }),
      onScroll: () => sent,
    }),
  );
  expect(text(markup)).toContain("Log mailer listening");
  expect(text(markup)).toContain("Error Node node exited");
});

test("each line names its level", async () => {
  const markup = await view(
    (["debug", "info", "log", "warn", "error"] as const).map((level) => line(level, level)),
  );
  const labels = [...markup.matchAll(/<span class="[^"]*">([A-Z]\w+)<\/span>/g)];
  expect(labels.map(([, label]) => label)).toEqual(["Debug", "Info", "Log", "Warn", "Error"]);
});

test("a view the viewer scrolled up offers the way back to the newest line", async () => {
  const lines = [line("listening", "log")];
  expect(await view(lines)).not.toContain("Jump to latest");
  expect(await view(lines, false)).toContain("Jump to latest");
});

const workersOf = (name: string): ConfigState => {
  const committed = fixtureCommittedWorkers(name);
  if (committed === undefined) throw new Error(`no fixture App ${name}`);
  const data = Effect.runSync(publicAppWorkers(committed));
  return ConfigState.Ready({ data });
};

test("the Logs panel waits for an App's Workers, then follows them all or the picked one", async () => {
  expect(logTarget("store-4b7e", ConfigState.Pending(), undefined)).toBeUndefined();
  // Every Worker by default, else the picked one, the primary Worker included.
  expect(logTarget("store-4b7e", workersOf("store-4b7e"), undefined)).toEqual({
    app: "store-4b7e",
    worker: null,
  });
  expect(logTarget("store-4b7e", workersOf("store-4b7e"), "store-4b7e")).toEqual({
    app: "store-4b7e",
    worker: "store-4b7e",
  });
  expect(logTarget("store-4b7e", workersOf("store-4b7e"), "gone")).toEqual({
    app: "store-4b7e",
    worker: null,
  });
  expect(logTarget("store-4b7e", workersOf("store-4b7e"), "store-api")).toEqual({
    app: "store-4b7e",
    worker: "store-api",
  });
  // Without committed Workers, or their configs, every line.
  expect(logTarget("scratch-e2b9", workersOf("scratch-e2b9"), undefined)).toEqual({
    app: "scratch-e2b9",
    worker: null,
  });
  const failed = ConfigState.Failed({ error: "unreachable" });
  expect(logTarget("store-4b7e", failed, "store-api")).toEqual({
    app: "store-4b7e",
    worker: null,
  });
});
