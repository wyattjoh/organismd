import { expect, test } from "bun:test";
import * as Option from "effect/Option";
import * as Schema from "effect/Schema";
import {
  AppsTable,
  InstanceCard,
  TopBar,
  cardHref,
  cpuUse,
  memoryInUse,
  nextSort,
  sidebarSlide,
  type AppSort,
} from "./console.ts";
import { fixtureStatus } from "./fixture.ts";
import { bytes } from "./format.ts";
import { renderView, sent } from "./render.test-util.ts";
import { AppRoute } from "./routes.ts";
import { Status, type AppStatus, type InstanceView } from "./status.ts";

const MiB = 1024 * 1024;

const card = (view: InstanceView) => renderView((h) => InstanceCard(h, view));

const table = (apps: readonly AppStatus[], sort: AppSort | null) =>
  renderView((h) => AppsTable(h, { apps, sort, onSort: sent }));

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

test("the Overview's card opens its own 24 hours, whatever range was looked at last", () => {
  const page = {
    _tag: "AppOverview" as const,
    params: { app: "shop" },
    search: { range: "30d" as const },
  };
  expect(cardHref(page, undefined)).toBe("/apps/shop/metrics");
  expect(cardHref(page, "api")).toBe("/apps/shop/metrics?worker=api");
});

test("an Instance card shows its memory against its Ceiling, CPU and OOM kills", async () => {
  const shown = text(
    await card(
      instance({
        memoryCurrentBytes: 768 * MiB,
        memoryPeakBytes: 900 * MiB,
        oomKills: 0,
        cpuPercent: 97.5,
      }),
    ),
  );
  expect(shown).toBe(
    "0 Ready Uptime 42s Ceiling 1.00 GiB CPU 97.5% In use 768 MiB · 75% Peak 900 MiB · 88% OOM kills 0 Restarts 0 PID 4100 Serves v1",
  );
});

test("an Instance card badges an OOM kill", async () => {
  const shown = text(
    await card(
      instance(
        { memoryCurrentBytes: 0, memoryPeakBytes: 1024 * MiB, oomKills: 1, cpuPercent: null },
        1024,
        { running: false, ready: false, health: "exited", exitReason: "oom" },
      ),
    ),
  );
  expect(shown).toStartWith("0 OOM Exited Uptime 42s");
  expect(shown).toContain("OOM kills 1");
});

test("an Instance card shows no OOM Tag, Pressured or Shedding Tag when calm", async () => {
  const shown = text(
    await card(instance({ memoryCurrentBytes: MiB, memoryPeakBytes: MiB, oomKills: 0 })),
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

test("an Instance card draws memory in use and peak as meters against its Ceiling", async () => {
  const markup = await card(
    instance({ memoryCurrentBytes: 768 * MiB, memoryPeakBytes: 900 * MiB }),
  );
  expect(meters(markup)).toEqual([
    { label: "In use", now: 768, max: 1024, text: "768 MiB · 75%" },
    { label: "Peak", now: 900, max: 1024, text: "900 MiB · 88%" },
  ]);
});

test("an Instance card's meters stop at the Ceiling but say how far past it the Instance is", async () => {
  const markup = await card(
    instance({ memoryCurrentBytes: 1100 * MiB, memoryPeakBytes: 2600 * MiB }, 1365),
  );
  expect(meters(markup)).toEqual([
    { label: "In use", now: 1100, max: 1365, text: "1.07 GiB · 81%" },
    { label: "Peak", now: 1365, max: 1365, text: "2.54 GiB · 190%" },
  ]);
});

test("an Instance card draws no meter without a Ceiling, a cgroup or a figure", async () => {
  const draw = async (view: InstanceView) => meters(await card(view));
  expect(await draw(instance({ memoryCurrentBytes: 768 * MiB }, null))).toEqual([]);
  expect(await draw(instance(null, null))).toEqual([]);
  expect(await draw(instance({ memoryCurrentBytes: null, memoryPeakBytes: null }))).toEqual([]);
});

test("an Instance under limits.mode none shows its figures as unavailable", async () => {
  const shown = text(await card(instance(null, null)));
  expect(shown).toBe(
    "0 Ready Uptime 42s Ceiling — CPU — In use — Peak — OOM kills — Restarts 0 PID 4100 Serves v1",
  );
});

test("an Instance card shows a failed probe, its error and its restart backoff", async () => {
  const shown = text(
    await card(
      instance(null, null, {
        ready: false,
        health: "not ready",
        error: "timed out",
        backoff: { delayMs: 16_000, remainingMs: 9_400 },
      }),
    ),
  );
  expect(shown).toStartWith("0 Not ready Uptime 42s");
  expect(shown).toEndWith("timed out Restarting in 9s of a 16s backoff");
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
  [...markup.matchAll(/<a[^>]*role="row"[^>]*>(.*?)<\/a>/g)].map(([, row]) => text(row ?? ""));

const apps = [
  named("blog", 512, [usage(100), usage(400)]),
  named("shop", undefined, [usage(900)]),
  named("idle", undefined, [instance({ memoryCurrentBytes: null })]),
  named("jobs", undefined, [usage(250)]),
];

test("the Apps table shows each App's memory as its highest Instance's percent of Ceiling", async () => {
  const shown = rows(await table(apps, null));
  expect(shown).toEqual([
    "blog Healthy v1 2 / 2 ready 40% 512 MiB — —",
    "shop Healthy v1 1 / 1 ready 90% auto — —",
    "idle Healthy v1 1 / 1 ready — auto — —",
    "jobs Healthy v1 1 / 1 ready 25% auto — —",
  ]);
});

test("the Apps table shows what each App stores, and when it was measured", async () => {
  const stored = { bytes: 3 * MiB, measuredAt: Date.UTC(2026, 0, 2, 3, 4, 5) };
  const markup = await table(
    [{ ...named("blog", 512, []), storageUse: stored }, named("shop", 512, [])],
    null,
  );
  expect(rows(markup).map((row) => row.endsWith("3 MiB"))).toEqual([true, false]);
  expect(rows(markup)[1]).toEndWith("— —");
  expect(markup).toContain('title="Measured 2026-01-02T03:04:05.000Z"');
});

test("CPU and memory add up over every Instance that reports them", async () => {
  const busy = (cpuPercent: number | null, inUseMb: number | null) =>
    instance({ cpuPercent, memoryCurrentBytes: inUseMb === null ? null : inUseMb * MiB });
  const measured = [
    named("blog", 512, [busy(12.5, 100), busy(30, 200)]),
    named("shop", undefined, [busy(null, 50), instance(null)]),
    named("idle", undefined, [busy(null, null)]),
  ];
  expect(cpuUse(measured)).toBe(42.5);
  expect(memoryInUse(measured)).toBe(350 * MiB);
  expect(cpuUse(measured.slice(1))).toBeNull();
  expect(memoryInUse([])).toBeNull();
  expect(rows(await table(measured, null)).map((row) => row.split(" ").at(-2))).toEqual([
    "42.5%",
    "—",
    "—",
  ]);
});

test("the Apps table sorts by memory use either way, Apps without a figure last", async () => {
  const order = async (sort: AppSort) =>
    rows(await table(apps, sort)).map((row) => row.split(" ")[0]);
  expect(await order("descending")).toEqual(["shop", "blog", "jobs", "idle"]);
  expect(await order("ascending")).toEqual(["jobs", "blog", "shop", "idle"]);
});

test("the memory use header says how the table is sorted and which way it sorts next", async () => {
  const header = async (sort: AppSort | null) =>
    (await table(apps, sort)).match(
      /<span role="columnheader"[^>]*?( aria-sort="\w+")?><button[^>]*>Memory use/,
    )?.[1];
  expect(await header(null)).toBeUndefined();
  expect(await header("descending")).toBe(' aria-sort="descending"');
  expect(await header("ascending")).toBe(' aria-sort="ascending"');
  expect(nextSort(null)).toBe("descending");
  expect(nextSort("descending")).toBe("ascending");
  expect(nextSort("ascending")).toBe("descending");
});

test("the Apps table flags an App with an OOM killed Instance", async () => {
  const killed = { memoryCurrentBytes: 1000 * MiB, oomKills: 2 };
  const shown = rows(
    await table(
      [
        named("chat", undefined, [usage(300), instance(killed, 1000)]),
        named("gone", undefined, [
          usage(200, 1000, { running: false, ready: false, health: "exited", exitReason: "oom" }),
        ]),
        named("shop", undefined, [usage(400)]),
      ],
      null,
    ),
  );
  expect(shown).toEqual([
    "chat Healthy v1 2 / 2 ready 100% OOM auto — —",
    "gone Down v1 0 / 1 ready 20% OOM auto — —",
    "shop Healthy v1 1 / 1 ready 40% auto — —",
  ]);
});

test("the Apps table marks a protected App", async () => {
  const shown = rows(
    await table(
      [{ ...named("vault", undefined, [usage(400)]), protect: true }, named("shop", undefined, [])],
      null,
    ),
  );
  expect(shown).toEqual([
    "vault Protected Healthy v1 1 / 1 ready 40% auto — —",
    "shop Down v1 0 / 0 ready — auto — —",
  ]);
});

test("the Apps table warns about an App over its storage limit", async () => {
  const shown = rows(
    await table(
      [
        {
          ...named("vault", undefined, [usage(400)]),
          storageUse: { bytes: 2 * MiB, measuredAt: 0 },
          storageWarnAtMb: 1,
          storageWarning: true,
        },
        { ...named("shop", undefined, []), storageWarnAtMb: 1 },
      ],
      null,
    ),
  );
  expect(shown).toEqual([
    `vault Healthy v1 1 / 1 ready 40% auto — ${bytes(2 * MiB)} Over 1 MiB`,
    "shop Down v1 0 / 0 ready — auto — —",
  ]);
});

test("the top bar warns while an App is over its storage limit", async () => {
  const bar = (over: Partial<AppStatus>) =>
    renderView((h) =>
      TopBar(h, {
        status: Schema.decodeUnknownSync(Status)(fixtureStatus),
        app: { ...named("vault", undefined, []), storageWarnAtMb: 512, ...over },
        page: { _tag: "AppOverview", params: { app: "vault" }, search: {} },
        feed: { snapshot: null, error: null, connected: true, updatedAt: 0 },
      }),
    );
  expect(text(await bar({ storageWarning: true }))).toContain("Over 512 MiB");
  expect(text(await bar({}))).not.toContain("Over 512 MiB");
});

test("the status Schema keeps each Instance's cgroup figures and no celld state", async () => {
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

test("the sidebar slides into an App and back, and stays put within one", () => {
  const slide = (from: string, to: string) => {
    const route = (path: string) => Option.getOrThrow(AppRoute.parse(path));
    return sidebarSlide(route(from), route(to));
  };
  expect(slide("/", "/apps/shop/logs")).toBe("sidebar-in");
  expect(slide("/apps/shop/logs", "/")).toBe("sidebar-out");
  expect(slide("/apps/shop", "/apps/shop/logs")).toBeUndefined();
  expect(slide("/apps/shop", "/apps/shop?worker=shop-mailer")).toBeUndefined();
});
