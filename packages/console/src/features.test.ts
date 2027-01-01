import { expect, test } from "bun:test";
import { SHOWS_LOGS, showsPage } from "./features.ts";

test("pages organismd has no data for stay hidden outside development", () => {
  expect(SHOWS_LOGS).toBe(false);
  expect(showsPage("AppMetrics")).toBe(true);
  expect(showsPage("AppLogs")).toBe(false);
  expect(showsPage("AppOverview")).toBe(true);
  expect(showsPage("AppInstances")).toBe(true);
});
