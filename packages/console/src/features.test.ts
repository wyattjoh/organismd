import { expect, test } from "bun:test";
import { SHOWS_LOGS, SHOWS_METRICS, showsPage } from "./features.ts";

test("pages organismd has no data for stay hidden outside development", () => {
  expect(SHOWS_METRICS).toBe(false);
  expect(SHOWS_LOGS).toBe(false);
  expect(showsPage("AppMetrics")).toBe(false);
  expect(showsPage("AppLogs")).toBe(false);
  expect(showsPage("AppOverview")).toBe(true);
  expect(showsPage("AppInstances")).toBe(true);
});
