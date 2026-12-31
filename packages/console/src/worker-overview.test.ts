import { expect, test } from "bun:test";
import * as Effect from "effect/Effect";
import { publicAppWorkers, publicStatus } from "./api.ts";
import type { AppWorkers } from "./config.ts";
import { ConfigState } from "./data.ts";
import { fixtureCommittedWorkers, fixtureStatus } from "./fixture.ts";
import { renderView, sent } from "./render.test-util.ts";
import { WorkerOverview } from "./worker-overview.ts";

const snapshot = (name: string) => {
  const app = Effect.runSync(publicStatus(fixtureStatus)).apps.find((app) => app.name === name);
  const committed = fixtureCommittedWorkers(name);
  if (!app || !committed) throw new Error(`no fixture App ${name}`);
  return { app, data: Effect.runSync(publicAppWorkers(committed)) };
};

const ready = (data: AppWorkers | null): ConfigState => ConfigState.Ready({ data });

const render = (
  name: string,
  worker: string | undefined = undefined,
  config: ConfigState = ready(snapshot(name).data),
) =>
  renderView((h) =>
    WorkerOverview(h, { app: snapshot(name).app, config, worker, onSelectWorker: () => sent }),
  );

const selected = (markup: string) =>
  markup.match(/aria-label="Worker ([^"]+)" aria-pressed="true"/)?.[1];

const listed = (markup: string) =>
  [...markup.matchAll(/aria-label="Worker ([^"]+)" aria-pressed/g)].map(([, label]) => label);

const bindings = (markup: string) =>
  [...markup.matchAll(/<section aria-label="(?!Worker overview")([^"]+)"/g)].map(([, l]) => l);

const entries = (markup: string) =>
  [...markup.matchAll(/data-wire="entry:([^":]+):([a-z]+):([^"]+)"/g)].map(
    ([, to, kind, value]) => [kind, value, to],
  );

test("an App opens on its primary Worker, reached from its entry points", async () => {
  const markup = await render("store-4b7e");
  expect(entries(markup)).toEqual([
    ["public", "store.example", "store-4b7e"],
    ["tailnet", "store-4b7e.example.ts.net", "store-4b7e"],
    ["cron", "*/5 * * * *", "store-4b7e"],
    ["tailnet", "store-api.example.ts.net", "store-api"],
    ["cron", "0 9 * * *", "store-email"],
  ]);
  expect(markup).toContain('href="https://store.example"');
  expect(selected(markup)).toBe("store-4b7e");
  expect(markup).toContain(">Primary<");
  expect(markup).not.toContain("Fleet");
  expect(bindings(markup)).toContain("Service binding");
});

test("a Worker reached only from another one shows only while it is selected", async () => {
  const opened = await render("jobs-2d9c");
  expect(listed(opened)).toEqual(["jobs-2d9c"]);
  expect(opened).toContain('title="jobs-runner"');
  const runner = await render("jobs-2d9c", "jobs-runner");
  expect(listed(runner)).toEqual(["jobs-2d9c", "jobs-runner"]);
  expect(selected(runner)).toBe("jobs-runner");
  expect(entries(runner)).toEqual(entries(opened));
  expect(runner).toContain("Called by");
  expect(runner).toContain("RUNNER_TOKEN");
  expect(opened).not.toContain("RUNNER_TOKEN");
});

test("a Worker without an address is entered on the App's own port, if primary", async () => {
  const { app, data } = snapshot("jobs-2d9c");
  const unexposed = {
    ...app,
    workers: app.workers.map((worker) => ({ ...worker, service: undefined })),
  };
  const markup = await renderView((h) =>
    WorkerOverview(h, {
      app: unexposed,
      config: ready(data),
      worker: undefined,
      onSelectWorker: () => sent,
    }),
  );
  expect(entries(markup)[0]).toEqual(["port", "Loopback only", "jobs-2d9c"]);
  expect(listed(markup)).toEqual(["jobs-2d9c"]);
});

test("a missing Worker, an obsolete one or the router falls back to the primary Worker", async () => {
  expect(selected(await render("sample", "removed-worker"))).toBe("api");
  const routed = await render("sample", "organism-router");
  expect(selected(routed)).toBe("api");
  expect(routed).not.toContain("__ORGANISM_");
});

test("only gated user Workers show committed Access scope", async () => {
  const name = "sample";
  const committed = fixtureCommittedWorkers(name)!;
  const access = {
    mode: "tailnet" as const,
    policyCount: 2,
    digest: "a".repeat(64),
    principals: ["private@example.test"],
  };
  const projected = Effect.runSync(
    publicAppWorkers({
      ...committed,
      workers: committed.workers.map((worker) =>
        worker.role === "member" ? worker : { ...worker, access },
      ),
    }),
  );
  expect(projected?.workers.find((worker) => worker.role === "primary")?.access).toEqual({
    mode: "tailnet",
    policyCount: 2,
    digest: access.digest,
  });
  expect(JSON.stringify(projected)).not.toContain("private@example.test");
  const markup = await render(name, undefined, ready(projected));
  expect(markup).toContain("Tailnet Access");
  expect(markup).toContain("Access policies");
  expect(markup).toContain(access.digest);
  // Only the primary Worker's card carries it, not the router's.
  expect(markup.match(/>Access policies</g)).toHaveLength(1);
  expect(await render(name)).not.toContain("Tailnet Access");
});

test("a single-Worker App shows its one Worker", async () => {
  const markup = await render("blog-91be");
  expect(listed(markup)).toEqual(["blog-91be"]);
  for (const binding of ["D1 database", "R2 bucket", "KV namespace", "Assets", "Environment"]) {
    expect(markup).toContain(`aria-label="${binding}"`);
  }
  expect(markup).toContain("WEBMENTION_TOKEN");
  expect(markup).not.toContain("not-for-the-public");
});

test("a binding to a missing Worker remains visible, including its entrypoint", async () => {
  const { data } = snapshot("sample");
  if (!data) throw new Error("no sample config");
  const changed = {
    ...data,
    workers: data.workers.map((worker) =>
      worker.role !== "primary"
        ? worker
        : {
            ...worker,
            config: {
              ...worker.config,
              services: [{ binding: "Missing", service: "gone", entrypoint: "Admin" }],
            },
          },
    ),
  };
  const markup = await render("sample", undefined, ready(changed));
  expect(markup).toContain("Missing");
  expect(markup).toContain("gone");
  expect(markup).toContain("no such Worker");
  expect(markup).toContain("entrypoint Admin");
});

test("pending, failed, and uncommitted configs show notices instead of bindings", async () => {
  expect(await render("sample", undefined, ConfigState.Pending())).toContain("Loading config");
  expect(await render("sample", undefined, ConfigState.Failed({ error: "offline" }))).toContain(
    "Couldn't read config",
  );
  expect(await render("sample", undefined, ready(null))).toContain("No Version committed");
});

test("a Worker without bindings shows an explicit empty state", async () => {
  const { data } = snapshot("console-a41f");
  if (!data) throw new Error("no console config");
  const changed = {
    ...data,
    workers: data.workers.map((worker) => ({
      ...worker,
      config: {
        ...worker.config,
        d1: [],
        r2: [],
        kv: [],
        producers: [],
        durableObjects: [],
        assets: null,
        vars: [],
        json: [],
        secrets: [],
        services: [],
      },
    })),
  };
  expect(await render("console-a41f", undefined, ready(changed))).toContain("No bindings");
});

test("a status from organismd before the rename names its primary Worker", () => {
  const renamed = JSON.parse(JSON.stringify(fixtureStatus).replaceAll('"primary"', '"anchor"'));
  expect(Effect.runSync(publicStatus(renamed))).toEqual(
    Effect.runSync(publicStatus(fixtureStatus)),
  );
});
