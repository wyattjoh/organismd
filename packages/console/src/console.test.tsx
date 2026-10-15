import { expect, test } from "bun:test";
import { renderToStaticMarkup } from "react-dom/server";
import * as Schema from "effect/Schema";
import { AppFacts, NodeCard } from "./console.tsx";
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
    "Serves none D1 hydration Cell Size Objects Status Elapsed Rate Filler:ab 4 MiB 1 Disabled",
  );
  expect(shown).toEndWith("off timed out");
});

test("the App overview shows the computed memory share, not only that it is automatic", () => {
  const memory = (status: AppStatus) =>
    text(renderToStaticMarkup(<AppFacts app={status} />)).match(
      /Memory per Node (.*) Placement/,
    )?.[1];
  expect(memory(app(undefined, [node(undefined, 1365)]))).toBe("1365 MB (automatic share)");
  expect(memory(app(512, [node(undefined, 512)]))).toBe("512 MB");
  expect(memory(app(undefined, []))).toBe("Automatic share");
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
