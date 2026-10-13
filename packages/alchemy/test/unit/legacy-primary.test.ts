import { describe, expect, test } from "bun:test";
import { Stack } from "alchemy/Stack";
import { State } from "alchemy/State";
import * as Effect from "effect/Effect";
import { pinnedNameRefusal } from "../../src/checks.ts";
import { legacyPrimaryAlias } from "../../src/legacy.ts";
import fixture from "./fixtures/legacy-primary-state.json";

describe("legacy primary script alias", () => {
  test("does not mistake the old App's actual primary script for a namespace rename", () => {
    const proof = {
      appName: fixture.app.attr.name,
      primaryWorkerName: fixture.app.props.worker.workerName,
    };
    expect(
      pinnedNameRefusal(fixture.app.attr.name, fixture.worker.attr.workerName, proof),
    ).toBeUndefined();
  });

  test.each([
    { appName: "other", primaryWorkerName: fixture.worker.attr.workerName },
    { appName: "jmapd", primaryWorkerName: "a-secondary-worker" },
  ])("refuses mismatched alias evidence %o", (proof) => {
    expect(pinnedNameRefusal("jmapd", fixture.worker.attr.workerName, proof)).toBeDefined();
  });

  test.each(["Bad_Name", "", "a".repeat(64)])("refuses an invalid target %s", (name) => {
    expect(
      pinnedNameRefusal(name, fixture.worker.attr.workerName, {
        appName: name,
        primaryWorkerName: fixture.worker.attr.workerName,
      }),
    ).toBeDefined();
  });
  test("ordinary generated-name pinning still refuses without legacy evidence", () => {
    expect(pinnedNameRefusal("jmapd", fixture.worker.attr.workerName)).toContain(
      "moving its Durable Object namespaces",
    );
  });
});

const recorded = [fixture.worker, fixture.app];

/**
 * Reads alias evidence against an isolated same-stack/stage state fixture.
 */
const resolve = (
  rows: any[] = recorded,
  pinned = "jmapd",
  current: unknown = fixture.worker.attr.workerName,
) => {
  const scope = (request: { stack: string; stage: string }) => {
    expect(request.stack).toBe("Legacy");
    expect(request.stage).toBe("prod");
  };
  return Effect.runPromise(
    legacyPrimaryAlias("Api", pinned, current as any).pipe(
      Effect.provideService(Stack, { name: "Legacy", stage: "prod" } as any),
      Effect.provideService(
        State,
        Effect.succeed({
          list: (request: any) => {
            scope(request);
            return Effect.succeed(rows.map((row) => row.fqn));
          },
          get: (request: any) => {
            scope(request);
            return Effect.succeed(rows.find((row) => row.fqn === request.fqn));
          },
        } as any),
      ),
    ) as Effect.Effect<{ appName: string; primaryWorkerName: string } | undefined>,
  );
};

describe("same-stack legacy-primary evidence", () => {
  test.each([null, 0, "", {}])("rejects malformed recorded identity %p", async (current) => {
    const worker = { ...fixture.worker, attr: { ...fixture.worker.attr, workerName: current } };
    const app = { ...fixture.app, props: { worker: { workerName: current } } };
    expect(await resolve([worker, app], "jmapd", current)).toBeUndefined();
    expect(
      pinnedNameRefusal("jmapd", current as any, {
        appName: "jmapd",
        primaryWorkerName: current as any,
      }),
    ).toBeDefined();
  });
  test("reads the genuine old primary through scoped state, afresh", async () => {
    expect(await resolve()).toEqual({
      appName: "jmapd",
      primaryWorkerName: fixture.worker.attr.workerName,
    });
    expect(await resolve([fixture.worker])).toBeUndefined();
  });

  test("accepts previous attributes while reconcile records an update", async () => {
    const worker = {
      ...fixture.worker,
      status: "updating",
      attr: undefined,
      old: { attr: fixture.worker.attr },
    };
    expect(await resolve([worker, fixture.app])).toBeDefined();
  });

  test("requires this Worker's persisted identity, not just a matching App", async () => {
    expect(await resolve([fixture.app])).toBeUndefined();
    const worker = { ...fixture.worker, attr: { ...fixture.worker.attr, workerName: "different" } };
    expect(await resolve([worker, fixture.app])).toBeUndefined();
  });

  test("never exempts an already migrated Worker", async () => {
    const worker = {
      ...fixture.worker,
      attr: { ...fixture.worker.attr, organism: { app: "jmapd" } },
    };
    expect(await resolve([worker, fixture.app])).toBeUndefined();
  });

  test("rejects missing primary provenance", async () => {
    const app = { ...fixture.app, props: { name: "jmapd" } };
    expect(await resolve([fixture.worker, app])).toBeUndefined();
  });

  test("rejects a cohosted Worker even when it matches a member list", async () => {
    const app = {
      ...fixture.app,
      props: {
        ...fixture.app.props,
        worker: { workerName: "another-primary" },
        cohosted: [fixture.app.props.worker],
        workerServices: { member: fixture.app.props.worker },
      },
    };
    expect(await resolve([fixture.worker, app])).toBeUndefined();
  });

  test("rejects a different target App and ambiguous primary claims", async () => {
    expect(await resolve(recorded, "other")).toBeUndefined();
    expect(await resolve([...recorded, { ...fixture.app, fqn: "Other" }])).toBeUndefined();
  });

  test("reads the committed App of a row an interrupted update left", async () => {
    const app = {
      ...fixture.app,
      status: "updating",
      attr: { name: "jmapd" },
      props: { name: "jmapd" },
      old: { attr: fixture.app.attr, props: fixture.app.props },
    };
    expect(await resolve([fixture.worker, app])).toEqual({
      appName: "jmapd",
      primaryWorkerName: fixture.worker.attr.workerName,
    });
    const stale = { ...app, old: { ...app.old, props: { name: "jmapd" } } };
    expect(await resolve([fixture.worker, stale])).toBeUndefined();
  });

  test("rejects an uncommitted App with partial attributes", async () => {
    const app = { ...fixture.app, status: "creating" };
    expect(await resolve([fixture.worker, app])).toBeUndefined();
  });
});
