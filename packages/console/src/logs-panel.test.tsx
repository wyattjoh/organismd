import { expect, test } from "bun:test";
import { renderToStaticMarkup } from "react-dom/server";
import { LogsView } from "./logs-panel.tsx";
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
    <LogsView lines={[line("listening", "log"), line("it broke", "error")]} />,
  );
  expect(markup).toContain('aria-label="Logs"');
  expect(text(markup)).toBe(
    "Logs 18:30:05.120 blog-91be.0 listening 18:30:05.120 blog-91be.0 it broke",
  );
});

test("the Logs panel says when it has no lines to show", () => {
  expect(text(renderToStaticMarkup(<LogsView lines={undefined} />))).toBe(
    "Logs Connecting to logs…",
  );
  expect(text(renderToStaticMarkup(<LogsView lines={[]} />))).toBe("Logs No log lines yet.");
});

test("the Logs panel labels the lines no Worker printed as the Node's", () => {
  const markup = renderToStaticMarkup(
    <LogsView lines={[line("listening", "log"), line("organism: node exited", "error", null)]} />,
  );
  expect(text(markup)).toBe(
    "Logs 18:30:05.120 blog-91be.0 listening 18:30:05.120 blog-91be.0 Node organism: node exited",
  );
});
