import { expect, test } from "bun:test";
import * as Option from "effect/Option";
import { AppRoute } from "./routes.ts";

const parse = (url: string) => Option.getOrThrow(AppRoute.parse(url));

test("every page of an App has its own path, which reads back as that page", () => {
  const page = { params: { app: "store-4b7e" }, search: { worker: "store-api" } };
  const paths = {
    AppOverview: "/apps/store-4b7e?worker=store-api",
    AppDeploys: "/apps/store-4b7e/deploys?worker=store-api",
    AppLogs: "/apps/store-4b7e/logs?worker=store-api",
    AppInstances: "/apps/store-4b7e/instances?worker=store-api",
    AppStatusJson: "/apps/store-4b7e/json?worker=store-api",
    AppConfigJson: "/apps/store-4b7e/json/config?worker=store-api",
  } as const;
  for (const [tag, path] of Object.entries(paths)) {
    expect(parse(path)).toMatchObject({ _tag: tag, ...page });
    expect(AppRoute.print(parse(path))).toBe(path);
  }
});

test("the Metrics page's range sits beside the Worker in its address", () => {
  const path = "/apps/store-4b7e/metrics?worker=store-api&range=7d";
  expect(parse(path)).toMatchObject({ search: { worker: "store-api", range: "7d" } });
  expect(AppRoute.print(parse(path))).toBe(path);
  expect(parse("/apps/store-4b7e/metrics?range=1y")).toMatchObject({ search: { range: "1y" } });
});

test("the root lists Apps, and any other path is not found", () => {
  expect(parse("/")._tag).toBe("Apps");
  expect(parse("/apps/store-4b7e/nope")._tag).toBe("NotFound");
});
