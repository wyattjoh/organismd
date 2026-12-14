import { expect, test } from "bun:test";
import { renderToStaticMarkup } from "react-dom/server";
import * as Schema from "effect/Schema";
import { AppFacts, AppsTable, InstanceCard, nextSort, type AppSort } from "./console.tsx";
import { fixtureStatus } from "./fixture.ts";
import { Status, type AppStatus, type InstanceView } from "./status.ts";

const MiB = 1024 * 1024;

const text = (markup: string) =>
  markup
    .replace(/<[^>]+>/g, " ")
    .replace(/\s+/g, " ")
    .trim();

const instance = (
  cgroup: NonNullable<InstanceView["cgroup"]> | null,
  memoryMb: number | null = 1024,
  overrides: Partial<InstanceView> = {},
): InstanceView => ({
  name: "0",
  id: "shop.0",
  pid: 4100,
  publicPort: 20000,
  running: true,
  ready: true,
  health: "ready",
  version: "v1",
  exitCode: null,
  error: null,
  restarts: 0,
  memoryMb,
  cgroup,
  uptimeSeconds: 42,
  backoff: null,
  ...overrides,
});

const app = (memoryMb: number | undefined, instances: InstanceView[]): AppStatus => ({
  name: "shop",
  ...(memoryMb === undefined ? {} : { memoryMb }),
  deleting: false,
  cleanupError: null,
  nextCleanupRetry: null,
  cleanupRetryRemainingMs: null,
  version: "v1",
  workers: [],
  instances,
  instanceHealth: {
    ready: instances.filter((candidate) => candidate.ready).length,
    total: instances.length,
  },
  converged: true,
});

test("an Instance card shows its memory against its Ceiling, CPU and OOM kills", () => {
  const shown = text(
    renderToStaticMarkup(
      <InstanceCard
        instance={instance({
          memoryCurrentBytes: 768 * MiB,
          memoryPeakBytes: 900 * MiB,
          oomKills: 0,
          cpuPercent: 97.5,
        })}
      />,
    ),
  );
  expect(shown).toBe(
    "0 Ready Uptime 42s Ceiling 1.00 GiB CPU 97.5% In use 768 MiB · 75% Peak 900 MiB · 88% OOM kills 0 Restarts 0 PID 4100 Serves v1",
  );
});

test("an Instance card badges an OOM kill", () => {
  const shown = text(
    renderToStaticMarkup(
      <InstanceCard
        instance={instance(
          { memoryCurrentBytes: 0, memoryPeakBytes: 1024 * MiB, oomKills: 1, cpuPercent: null },
          1024,
          { running: false, ready: false, health: "exited", exitReason: "oom" },
        )}
      />,
    ),
  );
  expect(shown).toStartWith("0 OOM Exited Uptime 42s");
  expect(shown).toContain("OOM kills 1");
});

test("an Instance card shows no OOM Tag, Pressured or Shedding Tag when calm", () => {
  const shown = text(
    renderToStaticMarkup(
      <InstanceCard
        instance={instance({ memoryCurrentBytes: MiB, memoryPeakBytes: MiB, oomKills: 0 })}
      />,
    ),
  );
  expect(shown).not.toContain("OOM Ready");
  expect(shown).not.toContain("Pressured");
  expect(shown).not.toContain("Shedding");
  expect(shown).not.toContain("Cell hydration");
});

/** Each `role="meter"` element's accessible label, values and text, in order. */
const meters = (markup: string) =>
  [...markup.matchAll(/<[^>]*role="meter"[^>]*>/g)].map(([tag]) => {
    const attr = (name: string) => tag.match(new RegExp(`${name}="([^"]*)"`))?.[1];
    return {
      label: attr("aria-label"),
      now: Number(attr("aria-valuenow")),
      max: Number(attr("aria-valuemax")),
      text: attr("aria-valuetext")?.replace(/&#x27;/g, "'"),
    };
  });

test("an Instance card draws memory in use and peak as meters against its Ceiling", () => {
  const markup = renderToStaticMarkup(
    <InstanceCard
      instance={instance({ memoryCurrentBytes: 768 * MiB, memoryPeakBytes: 900 * MiB })}
    />,
  );
  expect(meters(markup)).toEqual([
    { label: "In use", now: 768, max: 1024, text: "768 MiB · 75%" },
    { label: "Peak", now: 900, max: 1024, text: "900 MiB · 88%" },
  ]);
});

test("an Instance card's meters stop at the Ceiling but say how far past it the Instance is", () => {
  const markup = renderToStaticMarkup(
    <InstanceCard
      instance={instance({ memoryCurrentBytes: 1100 * MiB, memoryPeakBytes: 2600 * MiB }, 1365)}
    />,
  );
  expect(meters(markup)).toEqual([
    { label: "In use", now: 1100, max: 1365, text: "1.07 GiB · 81%" },
    { label: "Peak", now: 1365, max: 1365, text: "2.54 GiB · 190%" },
  ]);
});

test("an Instance card draws no meter without a Ceiling, a cgroup or a figure", () => {
  const draw = (view: InstanceView) =>
    meters(renderToStaticMarkup(<InstanceCard instance={view} />));
  expect(draw(instance({ memoryCurrentBytes: 768 * MiB }, null))).toEqual([]);
  expect(draw(instance(null, null))).toEqual([]);
  expect(draw(instance({ memoryCurrentBytes: null, memoryPeakBytes: null }))).toEqual([]);
});

test("an Instance under limits.mode none shows its figures as unavailable", () => {
  const shown = text(renderToStaticMarkup(<InstanceCard instance={instance(null, null)} />));
  expect(shown).toBe(
    "0 Ready Uptime 42s Ceiling — CPU — In use — Peak — OOM kills — Restarts 0 PID 4100 Serves v1",
  );
});

test("an Instance card shows a failed probe, its error and its restart backoff", () => {
  const shown = text(
    renderToStaticMarkup(
      <InstanceCard
        instance={instance(null, null, {
          ready: false,
          health: "not ready",
          error: "timed out",
          backoff: { delayMs: 16_000, remainingMs: 9_400 },
        })}
      />,
    ),
  );
  expect(shown).toStartWith("0 Not ready Uptime 42s");
  expect(shown).toEndWith("timed out Restarting in 9s of a 16s backoff");
});

test("the App overview shows the computed Ceiling, not only that it is automatic", () => {
  const memory = (status: AppStatus) =>
    text(renderToStaticMarkup(<AppFacts app={status} />)).match(/Memory per Instance (.*)$/)?.[1];
  expect(memory(app(undefined, [instance(null, 1365)]))).toBe("1365 MiB (automatic share)");
  expect(memory(app(512, [instance(null, 512)]))).toBe("512 MiB");
  expect(memory(app(undefined, []))).toBe("Automatic share");
  expect(text(renderToStaticMarkup(<AppFacts app={app(undefined, [])} />))).not.toContain(
    "Placement weight",
  );
});

const named = (
  name: string,
  memoryMb: number | undefined,
  instances: InstanceView[],
): AppStatus => ({
  ...app(memoryMb, instances),
  name,
});

const usage = (inUseMb: number, ceilingMb = 1000, overrides: Partial<InstanceView> = {}) =>
  instance({ memoryCurrentBytes: inUseMb * MiB }, ceilingMb, overrides);

const rows = (markup: string) =>
  [...markup.matchAll(/<button[^>]*role="row"[^>]*>(.*?)<\/button>/g)].map(([, row]) =>
    text(row ?? ""),
  );

const apps = [
  named("blog", 512, [usage(100), usage(400)]),
  named("shop", undefined, [usage(900)]),
  named("idle", undefined, [instance({ memoryCurrentBytes: null })]),
  named("jobs", undefined, [usage(250)]),
];

test("the Apps table shows each App's memory as its highest Instance's percent of Ceiling", () => {
  const shown = rows(
    renderToStaticMarkup(
      <AppsTable apps={apps} sort={null} onSort={() => {}} onSelect={() => {}} />,
    ),
  );
  expect(shown).toEqual([
    "blog Healthy v1 2 / 2 ready 40% 512 MiB",
    "shop Healthy v1 1 / 1 ready 90% auto",
    "idle Healthy v1 1 / 1 ready — auto",
    "jobs Healthy v1 1 / 1 ready 25% auto",
  ]);
});

test("the Apps table sorts by memory use either way, Apps without a figure last", () => {
  const order = (sort: AppSort) =>
    rows(
      renderToStaticMarkup(
        <AppsTable apps={apps} sort={sort} onSort={() => {}} onSelect={() => {}} />,
      ),
    ).map((row) => row.split(" ")[0]);
  expect(order("descending")).toEqual(["shop", "blog", "jobs", "idle"]);
  expect(order("ascending")).toEqual(["jobs", "blog", "shop", "idle"]);
});

test("the memory use header says how the table is sorted and which way it sorts next", () => {
  const header = (sort: AppSort | null) =>
    renderToStaticMarkup(
      <AppsTable apps={apps} sort={sort} onSort={() => {}} onSelect={() => {}} />,
    ).match(/<span role="columnheader"( aria-sort="\w+")?[^>]*><button[^>]*>Memory use/)?.[1];
  expect(header(null)).toBeUndefined();
  expect(header("descending")).toBe(' aria-sort="descending"');
  expect(header("ascending")).toBe(' aria-sort="ascending"');
  expect(nextSort(null)).toBe("descending");
  expect(nextSort("descending")).toBe("ascending");
  expect(nextSort("ascending")).toBe("descending");
});

test("the Apps table flags an App with an OOM killed Instance", () => {
  const killed = { memoryCurrentBytes: 1000 * MiB, oomKills: 2 };
  const shown = rows(
    renderToStaticMarkup(
      <AppsTable
        apps={[
          named("chat", undefined, [usage(300), instance(killed, 1000)]),
          named("gone", undefined, [
            usage(200, 1000, { running: false, ready: false, health: "exited", exitReason: "oom" }),
          ]),
          named("shop", undefined, [usage(400)]),
        ]}
        sort={null}
        onSort={() => {}}
        onSelect={() => {}}
      />,
    ),
  );
  expect(shown).toEqual([
    "chat Healthy v1 2 / 2 ready 100% OOM auto",
    "gone Down v1 0 / 1 ready 20% OOM auto",
    "shop Healthy v1 1 / 1 ready 40% auto",
  ]);
});

test("the status Schema keeps each Instance's cgroup figures and no celld state", () => {
  const status = Schema.decodeUnknownSync(Status)(fixtureStatus);
  const chat = status.apps.find((candidate) => candidate.name === "chat-07aa");
  expect(chat?.instances[0]?.cgroup).toMatchObject({
    memoryCurrentBytes: expect.any(Number),
    memoryPeakBytes: expect.any(Number),
    oomKills: 1,
    cpuPercent: expect.any(Number),
  });
  expect(chat?.instances[1]).toMatchObject({ health: "backoff", exitReason: "oom" });
  expect(chat?.instanceHealth).toEqual({ ready: 1, total: 2 });
  expect(chat?.instances[0]).not.toHaveProperty("celld");
  expect(chat).not.toHaveProperty("placementWeight");
});
