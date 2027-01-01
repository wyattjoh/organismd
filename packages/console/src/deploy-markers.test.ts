import { expect, test } from "bun:test";
import { formatTime } from "./chart-geometry.ts";
import { clustersOf, DeployStripView, deploysWithin } from "./deploy-markers.ts";
import type { Deploy } from "./deploys.ts";
import { renderView } from "./render.test-util.ts";

const HOUR = 3_600_000;
const start = Date.UTC(2026, 11, 1);
const end = start + 100 * HOUR;

// A deploy `hours` into a line 1000 px long, 10 px an hour.
const deploy = (hours: number, version = "v1", recovered = false): Deploy => ({
  time: start + hours * HOUR,
  version,
  changed: [],
  recovered,
});

const render = (history: readonly Deploy[]) =>
  renderView((h) => DeployStripView(h, { history, start, end, width: 1_000 }));

const labels = (markup: string) =>
  [...markup.matchAll(/<button[^>]*aria-label="([^"]*)"/g)].map(([, label]) => label);

test("only deploys in the range are marked, oldest first", () => {
  const held = deploysWithin([deploy(101), deploy(50), deploy(2), deploy(-1)], start, end);
  expect(held.map(({ time }) => (time - start) / HOUR)).toEqual([2, 50]);
});

test("deploys nearer than a marker's width are one marker, and markers never overlap", () => {
  const deploys = [10, 11, 12, 13, 14, 15, 16, 60].map((hours) => deploy(hours));
  const clusters = clustersOf(deploys, start, end, 1_000);
  expect(clusters.map((cluster) => cluster.deploys.length)).toEqual([3, 3, 1, 1]);
  const places = clusters.map(({ at }) => at * 1_000);
  places.slice(1).forEach((x, i) => expect(x - places[i]!).toBeGreaterThanOrEqual(28));
  // A longer line tells more apart.
  expect(clustersOf(deploys, start, end, 10_000)).toHaveLength(8);
});

test("a Version is written only where no neighbour's would meet it", () => {
  const clusters = clustersOf(
    [deploy(1), deploy(20), deploy(25), deploy(60), deploy(99)],
    start,
    end,
    1_000,
  );
  expect(clusters.map(({ label }) => label)).toEqual([
    "left",
    undefined,
    undefined,
    "center",
    "right",
  ]);
  expect(clustersOf([deploy(1), deploy(11)], start, end, 1_000).map(({ label }) => label)).toEqual([
    undefined,
    "center",
  ]);
});

test("each marker names its Versions and times, one Version twice among them", async () => {
  const markup = await render([
    deploy(50.5, "sha256:abcdef0123456789", true),
    deploy(50),
    deploy(49.9),
  ]);
  expect(labels(markup)).toEqual([
    `3 deploys, ${formatTime(deploy(49.9).time)} to ${formatTime(deploy(50.5).time)}: v1, v1, abcdef0123 (recovered)`,
  ]);
  expect(markup.match(/<li/g)).toHaveLength(3);
  expect(markup).toContain("Recovered: found then, after a restart.");
  const one = await render([deploy(30, "v7")]);
  expect(labels(one)).toEqual([`Deploy of v7 at ${formatTime(deploy(30).time)}`]);
});

test("a full history that begins within the range says earlier ones are gone", async () => {
  const full = Array.from({ length: 50 }, (_, i) => deploy(90 - i));
  expect(await render(full)).toContain(
    `Only the last 50 deploys are kept. Any before ${formatTime(deploy(41).time)}`,
  );
  expect(await render(full.slice(1))).not.toContain("deploys are kept");
  // One that reaches back past the range has lost nothing of it.
  expect(await render([...full.slice(1), deploy(-5)])).not.toContain("deploys are kept");
  expect(await render([])).toContain("No deploys marked in this range.");
});
