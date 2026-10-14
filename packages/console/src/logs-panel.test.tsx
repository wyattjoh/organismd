import { expect, test } from "bun:test";
import { renderToStaticMarkup } from "react-dom/server";
import * as Effect from "effect/Effect";
import { publicAppWorkers } from "./api.ts";
import type { AppWorkers } from "./config.ts";
import type { DataState } from "./data.ts";
import { fixtureCommittedWorkers } from "./fixture.ts";
import { logTarget, LogsView } from "./logs-panel.tsx";
import type { LogLine } from "./messages.ts";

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

const text = (markup: string) =>
  markup
    .replace(/<[^>]+>/g, " ")
    .replace(/\s+/g, " ")
    .trim();

test("the Logs panel shows each line's time, Node and message", () => {
  const markup = renderToStaticMarkup(
    <LogsView lines={[line("listening", "log"), line("it broke", "error")]} offset={0} />,
  );
  expect(markup).toContain('aria-label="Logs"');
  expect(text(markup)).toBe(
    "Logs 18:30:05.120 blog-91be.0 Log listening 18:30:05.120 blog-91be.0 Error it broke",
  );
});

test("the Logs panel says when it has no lines to show", () => {
  expect(text(renderToStaticMarkup(<LogsView lines={undefined} offset={0} />))).toBe(
    "Logs Connecting to logs…",
  );
  expect(text(renderToStaticMarkup(<LogsView lines={[]} offset={0} />))).toBe(
    "Logs No log lines yet.",
  );
});

test("the Logs panel labels the lines no Worker printed as the Node's", () => {
  const markup = renderToStaticMarkup(
    <LogsView
      lines={[line("listening", "log"), line("organism: node exited", "error", null)]}
      offset={0}
    />,
  );
  expect(text(markup)).toBe(
    "Logs 18:30:05.120 blog-91be.0 Log listening 18:30:05.120 blog-91be.0 Error Node organism: node exited",
  );
});

test("each level reads as a Tag in its tone", () => {
  const markup = renderToStaticMarkup(
    <LogsView
      lines={(["debug", "info", "log", "warn", "error"] as const).map((level) =>
        line(level, level),
      )}
      offset={0}
    />,
  );
  const tags = [...markup.matchAll(/<span style="[^"]*" class="([^"]*)">(\w+)<\/span>/g)];
  expect(tags.map(([, , label]) => label)).toEqual(["Debug", "Info", "Log", "Warn", "Error"]);
});

const workersOf = (name: string): DataState<AppWorkers | null> => {
  const committed = fixtureCommittedWorkers(name);
  if (committed === undefined) throw new Error(`no fixture App ${name}`);
  const data = Effect.runSync(publicAppWorkers(committed));
  return { isPending: false, isError: false, data, error: undefined };
};

test("the Logs panel waits for an App's Workers, then follows the focused one", () => {
  const pending: DataState<AppWorkers | null> = {
    isPending: true,
    isError: false,
    data: undefined,
    error: undefined,
  };
  expect(logTarget("store-4b7e", pending, undefined)).toBeUndefined();
  // The anchor by default, else the Worker the Overview focuses.
  expect(logTarget("store-4b7e", workersOf("store-4b7e"), undefined)).toEqual({
    app: "store-4b7e",
    worker: "store-4b7e",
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
  const failed: DataState<AppWorkers | null> = {
    isPending: false,
    isError: true,
    data: undefined,
    error: new Error("unreachable"),
  };
  expect(logTarget("store-4b7e", failed, "store-api")).toEqual({
    app: "store-4b7e",
    worker: null,
  });
});
