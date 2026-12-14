import { expect, test } from "bun:test";
import { decodeSubscribe } from "./messages.ts";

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
