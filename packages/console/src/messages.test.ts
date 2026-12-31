import { expect, test } from "bun:test";
import { decodeSubscribe, decodeWatchDeploys, MAX_CLIENT_FRAME } from "./messages.ts";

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
