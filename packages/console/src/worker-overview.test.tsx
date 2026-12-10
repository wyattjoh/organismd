import { expect, test } from "bun:test";
import * as Effect from "effect/Effect";
import { renderToStaticMarkup } from "react-dom/server";
import { publicAppWorkers, publicStatus } from "./api.ts";
import type { AppWorkers } from "./config.ts";
import type { DataState } from "./data.ts";
import { fixtureCommittedWorkers, fixtureStatus } from "./fixture.ts";
import { WorkerOverview } from "./worker-overview.tsx";

const snapshot = (name: string) => {
  const app = Effect.runSync(publicStatus(fixtureStatus)).apps.find((app) => app.name === name);
  const committed = fixtureCommittedWorkers(name);
  if (!app || !committed) throw new Error(`no fixture App ${name}`);
  return { app, data: Effect.runSync(publicAppWorkers(committed)) };
};

const ready = (data: AppWorkers | null): DataState<AppWorkers | null> => ({
  isPending: false,
  isError: false,
  data,
  error: undefined,
});

const render = (
  name: string,
  worker: string | undefined = undefined,
  state: DataState<AppWorkers | null> = ready(snapshot(name).data),
) =>
  renderToStaticMarkup(
    <WorkerOverview
      app={snapshot(name).app}
      workers={state}
      worker={worker}
      onSelectWorker={() => {}}
    />,
  );

const focused = (markup: string) =>
  markup.match(/<section aria-label="Worker (?!overview")([^"]+)"/)?.[1];

test("a routed App defaults to its anchor below the App map", () => {
  const markup = render("sample");
  expect(markup).toContain('aria-label="App Worker map"');
  expect(focused(markup)).toBe("organismsample-api-dev-omk2uz4mog");
  expect(markup).toContain("Anchor Worker");
  expect(markup).toContain('aria-label="Queue consumer"');
  expect(markup).toContain('aria-label="Service binding"');
  expect(markup).toContain("Greeter");
  expect(markup).not.toContain("PROTOTYPE");
  expect(markup).not.toContain("Current strip");
});

test("focusing a member shows its own inputs and bindings and links its neighbours", () => {
  const markup = render("sample", "organismsample-greeter-dev-x81vq0fz3c");
  expect(focused(markup)).toBe("organismsample-greeter-dev-x81vq0fz3c");
  expect(markup).toContain('aria-label="Called by"');
  expect(markup).toContain("Greeter");
  expect(markup).toContain('title="organismsample-api-dev-omk2uz4mog"');
  expect(markup).toContain('title="organismsample-mailer-dev-p3rr66xq2k"');
  expect(markup).toContain("Greetings");
  expect(markup).toContain("0 * * * *");
  expect(markup).not.toContain("Outbox");
});

test("a missing or obsolete Worker focus falls back to the anchor", () => {
  expect(focused(render("sample", "removed-worker"))).toBe(focused(render("sample")));
});

test("the router shows infrastructure Worker Services rather than reserved bindings", () => {
  const markup = render("sample", "organism-router");
  expect(focused(markup)).toBe("organism-router");
  expect(markup).toContain('aria-label="Worker Services"');
  expect(markup).toContain("Crons · every Worker");
  expect(markup).not.toContain("__ORGANISM_WORKER_");
  expect(markup).not.toContain("__ORGANISM_ROUTES");
});

test("only gated user Workers show committed Access scope", () => {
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
  expect(projected?.workers.find((worker) => worker.role === "anchor")?.access).toEqual({
    mode: "tailnet",
    policyCount: 2,
    digest: access.digest,
  });
  expect(JSON.stringify(projected)).not.toContain("private@example.test");
  const markup = render(name, undefined, ready(projected));
  expect(markup).toContain("Tailnet Access");
  expect(markup).toContain("Access policies");
  expect(markup).toContain(access.digest);
  expect(render(name, "organism-router", ready(projected))).not.toContain("Tailnet Access");
  expect(render(name)).not.toContain("Tailnet Access");
});

test("a single-Worker App shows its graph without the multi-Worker map", () => {
  const markup = render("blog-91be");
  expect(markup).not.toContain('aria-label="App Worker map"');
  expect(focused(markup)).toBe("blog-91be");
  for (const binding of ["D1 database", "R2 bucket", "KV namespace", "Assets", "Environment"]) {
    expect(markup).toContain(`aria-label="${binding}"`);
  }
  expect(markup).toContain("WEBMENTION_TOKEN");
  expect(markup).not.toContain("not-for-the-public");
});

test("a binding to a missing Worker remains visible, including its entrypoint", () => {
  const { data } = snapshot("sample");
  if (!data) throw new Error("no sample config");
  const changed = {
    ...data,
    workers: data.workers.map((worker) =>
      worker.role !== "anchor"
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
  const markup = render("sample", undefined, ready(changed));
  expect(markup).toContain("Missing");
  expect(markup).toContain("gone");
  expect(markup).toContain("no such Worker");
  expect(markup).toContain("entrypoint Admin");
});

test("pending, failed, and uncommitted configs show notices instead of bindings", () => {
  expect(
    render("sample", undefined, {
      isPending: true,
      isError: false,
      data: undefined,
      error: undefined,
    }),
  ).toContain("Loading config");
  expect(
    render("sample", undefined, {
      isPending: false,
      isError: true,
      data: undefined,
      error: new Error("offline"),
    }),
  ).toContain("Couldn&#x27;t read config");
  expect(render("sample", undefined, ready(null))).toContain("No Version committed");
});

test("a Worker without bindings shows an explicit empty state", () => {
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
  expect(render("console-a41f", undefined, ready(changed))).toContain("No bindings");
});
