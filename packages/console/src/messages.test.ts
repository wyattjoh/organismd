import { expect, test } from "bun:test";
import {
  decodeSubscribe,
  decodeWatchDeploys,
  decodeWatchMetrics,
  MAX_CLIENT_FRAME,
} from "./messages.ts";

const frame = (app: unknown, worker: unknown) => JSON.stringify({ type: "subscribe", app, worker });

test("a subscribe frame names an App and Worker only by valid script names", () => {
  expect(decodeSubscribe(frame("store-4b7e", "store-api"))).toEqual({
    type: "subscribe",
    app: "store-4b7e",
    worker: "store-api",
  });
  expect(decodeSubscribe(frame(null, null))).toEqual({
    type: "subscribe",
    app: null,
    worker: null,
  });
  // Nothing a viewer sends can steer organismd's request: no path, query or
  // encoded text, and nothing outside organismd's script names.
  for (const [app, worker] of [
    ["store-4b7e?tail=1", null],
    ["..", null],
    ["../events", null],
    ["store-4b7e/workers", null],
    ["store%2F4b7e", null],
    ["Store", null],
    ["-store", null],
    ["a".repeat(64), null],
    ["", null],
    ["store-4b7e", "store-api&tail=1"],
    ["store-4b7e", "store api"],
    ["store-4b7e", ""],
    [null, "store-api"],
  ]) {
    expect(decodeSubscribe(frame(app, worker))).toBeUndefined();
  }
});

test("a deploys frame names an App only by a valid name, never a path, and is small", () => {
  const watch = (app: unknown) => JSON.stringify({ type: "deploys", app });
  expect(decodeWatchDeploys(watch("store-4b7e"))).toEqual({ type: "deploys", app: "store-4b7e" });
  expect(decodeWatchDeploys(watch(null))).toEqual({ type: "deploys", app: null });
  for (const app of ["../events", "a/deploys", "a?x=1", "a%2F", "A", "", "a".repeat(64), 1]) {
    expect(decodeWatchDeploys(watch(app))).toBeUndefined();
  }
  const padded = JSON.stringify({ type: "deploys", app: "a", pad: "x".repeat(MAX_CLIENT_FRAME) });
  expect(decodeWatchDeploys(padded)).toBeUndefined();
});

test("a metrics frame names an App, a Worker and a range only by what organismd takes", () => {
  const watch = (app: unknown, worker: unknown, range: unknown) =>
    JSON.stringify({ type: "metrics", app, worker, range });
  for (const [worker, range] of [
    [null, "24h"],
    ["store-api", "7d"],
    ["store-api", "30d"],
  ] as const) {
    expect(decodeWatchMetrics(watch("store-4b7e", worker, range))).toEqual({
      type: "metrics",
      app: "store-4b7e",
      worker,
      range,
    });
  }
  const stopped = { type: "metrics", app: null, worker: null, range: "24h" } as const;
  expect(decodeWatchMetrics(JSON.stringify({ type: "metrics", app: null }))).toEqual(stopped);
  expect(decodeWatchMetrics(watch(null, null, "7d"))).toEqual(stopped);
  for (const [app, worker, range] of [
    ["../events", null, "24h"],
    ["a?range=30d", null, "24h"],
    ["shop", "a&worker=b", "24h"],
    ["shop", null, "1h"],
    ["shop", null, "24h&x=1"],
    [null, "shop", "24h"],
    ["shop", null, undefined],
    ["shop", undefined, "24h"],
  ]) {
    expect(decodeWatchMetrics(watch(app, worker, range))).toBeUndefined();
  }
  const padded = JSON.stringify({
    type: "metrics",
    app: null,
    pad: "x".repeat(MAX_CLIENT_FRAME),
  });
  expect(decodeWatchMetrics(padded)).toBeUndefined();
});
