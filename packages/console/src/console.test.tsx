import { expect, test } from "bun:test";
import { renderToStaticMarkup } from "react-dom/server";
import * as Schema from "effect/Schema";
import { AppFacts, AppsTable, NodeCard, nextSort, type AppSort } from "./console.tsx";
import { fixtureStatus } from "./fixture.ts";
import { Status, type AppStatus, type NodeView } from "./status.ts";

const MiB = 1024 * 1024;

const text = (markup: string) =>
  markup
    .replace(/<[^>]+>/g, " ")
    .replace(/\s+/g, " ")
    .trim();

const node = (celld: Partial<NonNullable<NodeView["celld"]>> | undefined, memoryMb = 1024) =>
  ({
    name: "shop-0",
    id: "shop.0",
    pid: 4100,
    publicPort: 20000,
    internalPort: 20001,
    running: true,
    healthy: true,
    exitCode: null,
    error: null,
    restarts: 0,
    memoryMb,
    placementWeight: null,
    uptimeSeconds: 42,
    backoff: null,
    ...(celld && {
      celld: {
        ownedCells: 7,
        rssBytes: 900 * MiB,
        version: "v1",
        error: null,
        ...celld,
      },
    }),
  }) satisfies NodeView;

const app = (memoryMb: number | undefined, nodes: NodeView[]): AppStatus => ({
  name: "shop",
  ...(memoryMb === undefined ? {} : { memoryMb }),
  deleting: false,
  cleanupError: null,
  nextCleanupRetry: null,
  cleanupRetryRemainingMs: null,
  version: "v1",
  workers: [],
  nodes,
  converged: true,
});

test("a Node card shows its memory against its ceiling, CPU and warm-up counts", () => {
  const shown = text(
    renderToStaticMarkup(
      <NodeCard
        node={node({
          inUseBytes: 768 * MiB,
          cpuPercent: 97.5,
          pressured: false,
          shedding: null,
          restoring: 3,
          activating: 2,
          capacityWaiting: 5,
        })}
      />,
    ),
  );
  expect(shown).toBe(
    "shop-0 Healthy Uptime 42s Ceiling 1.00 GiB CPU 97.5% In use 768 MiB · 75% RSS 900 MiB · 88% Cells 7 Restoring 3 Activating 2 Capacity waits 5 Restarts 0 PID 4100 Serves v1",
  );
});

test("a Node card badges pressure and shedding with its reason", () => {
  const shown = text(
    renderToStaticMarkup(
      <NodeCard
        node={node({
          inUseBytes: 1100 * MiB,
          rssBytes: 1300 * MiB,
          pressured: true,
          shedding: "memory",
        })}
      />,
    ),
  );
  expect(shown).toStartWith("shop-0 Pressured Shedding: memory Healthy Uptime 42s");
  expect(shown).toContain("In use 1.07 GiB · 107%");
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

test("a Node card draws in use and RSS as meters against its ceiling", () => {
  const markup = renderToStaticMarkup(
    <NodeCard node={node({ inUseBytes: 768 * MiB, rssBytes: 900 * MiB })} />,
  );
  expect(meters(markup)).toEqual([
    { label: "In use", now: 768, max: 1024, text: "768 MiB · 75%" },
    { label: "RSS", now: 900, max: 1024, text: "900 MiB · 88%" },
  ]);
});

test("a Node card's meters stop at the ceiling but say how far past it the Node is", () => {
  const markup = renderToStaticMarkup(
    <NodeCard
      node={node({ inUseBytes: 1100 * MiB, rssBytes: 2600 * MiB, shedding: "memory" }, 1365)}
    />,
  );
  expect(meters(markup)).toEqual([
    { label: "In use", now: 1100, max: 1365, text: "1.07 GiB · 81%" },
    { label: "RSS", now: 1365, max: 1365, text: "2.54 GiB · 190%" },
  ]);
});

test("a Node card draws no meter without a ceiling or a figure", () => {
  expect(
    meters(renderToStaticMarkup(<NodeCard node={node({ inUseBytes: 768 * MiB }, 0)} />)),
  ).toEqual([]);
  expect(meters(renderToStaticMarkup(<NodeCard node={node(undefined)} />))).toEqual([]);
  expect(
    meters(renderToStaticMarkup(<NodeCard node={node({ rssBytes: null, inUseBytes: null })} />)),
  ).toEqual([]);
});

test("a Node card's meter draws only the figures celld reported", () => {
  expect(
    meters(renderToStaticMarkup(<NodeCard node={node({ inUseBytes: null })} />)).map(
      (meter) => meter.label,
    ),
  ).toEqual(["RSS"]);
});

test("a Node card whose celld state is unreadable shows its error and no figures", () => {
  const shown = text(
    renderToStaticMarkup(
      <NodeCard
        node={node({ ownedCells: null, rssBytes: null, version: null, error: "timed out" })}
      />,
    ),
  );
  expect(shown).toBe(
    "shop-0 Unreachable Uptime 42s Ceiling 1.00 GiB CPU — In use — RSS — Cells — Restoring — Activating — Capacity waits — Restarts 0 PID 4100 Serves none timed out",
  );
});

test("a Node card lists its paged cells' hydration, even while celld's state is unreadable", () => {
  const shown = text(
    renderToStaticMarkup(
      <NodeCard
        node={node({
          ownedCells: null,
          rssBytes: null,
          version: null,
          error: "timed out",
          hydration: [
            {
              cell: "Filler:ab",
              status: "disabled",
              startedAt: Date.now() - 60_000,
              restoreObjects: 1,
              restoreBytes: 4 * MiB,
              rateMbps: 0,
              completed: null,
            },
          ],
        })}
      />,
    ),
  );
  expect(shown).toContain(
    "Serves none Cell hydration Cell Size Objects Status Loaded Elapsed Rate Filler:ab 4 MiB 1 Disabled",
  );
  expect(shown).toEndWith("off timed out");
});

test("the App overview shows the computed memory share, not only that it is automatic", () => {
  const memory = (status: AppStatus) =>
    text(renderToStaticMarkup(<AppFacts app={status} />)).match(
      /Memory per Node (.*) Placement/,
    )?.[1];
  expect(memory(app(undefined, [node(undefined, 1365)]))).toBe("1365 MiB (automatic share)");
  expect(memory(app(512, [node(undefined, 512)]))).toBe("512 MiB");
  expect(memory(app(undefined, []))).toBe("Automatic share");
});

const named = (name: string, memoryMb: number | undefined, nodes: NodeView[]): AppStatus => ({
  ...app(memoryMb, nodes),
  name,
});

const usage = (inUseMb: number, ceilingMb = 1000) =>
  node({ inUseBytes: inUseMb * MiB, pressured: false, shedding: null }, ceilingMb);

const rows = (markup: string) =>
  [...markup.matchAll(/<button[^>]*role="row"[^>]*>(.*?)<\/button>/g)].map(([, row]) =>
    text(row ?? ""),
  );

const apps = [
  named("blog", 512, [usage(100), usage(400)]),
  named("shop", undefined, [usage(900)]),
  named("idle", undefined, [node({ inUseBytes: null })]),
  named("jobs", undefined, [usage(250)]),
];

test("the Apps table shows each App's memory as its highest Node's percent of ceiling", () => {
  const shown = rows(
    renderToStaticMarkup(
      <AppsTable apps={apps} sort={null} onSort={() => {}} onSelect={() => {}} />,
    ),
  );
  expect(shown).toEqual([
    "blog Healthy v1 2 / 2 healthy 40% 512 MiB",
    "shop Healthy v1 1 / 1 healthy 90% auto",
    "idle Healthy v1 1 / 1 healthy — auto",
    "jobs Healthy v1 1 / 1 healthy 25% auto",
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

test("the Apps table flags an App with a pressured or shedding Node", () => {
  const shown = rows(
    renderToStaticMarkup(
      <AppsTable
        apps={[
          named("chat", undefined, [
            usage(300),
            node({ inUseBytes: 1100 * MiB, pressured: true, shedding: "memory" }, 1000),
          ]),
          named("blog", undefined, [
            usage(200),
            node({ inUseBytes: 950 * MiB, pressured: true }, 1000),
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
    "chat Healthy v1 2 / 2 healthy 110% Pressured Shedding: memory auto",
    "blog Healthy v1 2 / 2 healthy 95% Pressured auto",
    "shop Healthy v1 1 / 1 healthy 40% auto",
  ]);
});

test("the status Schema keeps each Node's pressure figures", () => {
  const status = Schema.decodeUnknownSync(Status)(fixtureStatus);
  const celld = status.apps.find((candidate) => candidate.name === "chat-07aa")?.nodes[0]?.celld;
  expect(celld).toMatchObject({
    inUseBytes: expect.any(Number),
    cpuPercent: expect.any(Number),
    pressured: true,
    memoryHeadroom: false,
    shedding: "memory",
    restoring: expect.any(Number),
    activating: expect.any(Number),
    capacityWaiting: expect.any(Number),
  });
});
