import { expect, test } from "bun:test";
import { renderView } from "./render.test-util.ts";
import type { AppPage } from "./routes.ts";
import { Navigation, Sidebar } from "./sidebar.ts";
import type { AppStatus } from "./status.ts";

const app = (name: string, instances = 0): AppStatus => ({
  name,
  deleting: false,
  cleanupError: null,
  nextCleanupRetry: null,
  cleanupRetryRemainingMs: null,
  version: "v1",
  workers: [],
  instances: Array.from({ length: instances }, (_, index) => ({
    name: String(index),
    id: `${name}.${index}`,
    pid: 4100,
    publicPort: 20000,
    running: true,
    ready: true,
    health: "ready" as const,
    version: "v1",
    exitCode: null,
    error: null,
    restarts: 0,
    memoryMb: null,
    cgroup: null,
    uptimeSeconds: 42,
    backoff: null,
  })),
  instanceHealth: { ready: instances, total: instances },
  converged: true,
});

const apps = [app("blog", 1), app("shop", 2)];

const page = (tag: AppPage["_tag"]): AppPage => ({
  _tag: tag,
  params: { app: "shop" },
  search: { worker: "shop-mailer" },
});

const links = (markup: string) =>
  [...markup.matchAll(/<a\b([^>]*)>(.*?)<\/a>/g)].map(([, attrs = "", content = ""]) => ({
    href: attrs.match(/href="([^"]*)"/)?.[1],
    name:
      attrs.match(/aria-label="([^"]*)"/)?.[1] ??
      content
        .replace(/<[^>]+>/g, " ")
        .replace(/\s+/g, " ")
        .trim(),
    current: attrs.includes('aria-current="page"'),
  }));

const navigation = async (shown: AppPage | undefined) =>
  links(await renderView((h) => h.div.children(Navigation(h, { apps, page: shown }))));

test("the root's navigation lists each App with its health", async () => {
  expect(await navigation(undefined)).toEqual([
    { href: "/", name: "Organism", current: false },
    { href: "/", name: "Apps", current: true },
    { href: "/apps/blog", name: "blog Healthy", current: false },
    { href: "/apps/shop", name: "shop Healthy", current: false },
  ]);
});

test("an App's navigation leads back to the Apps and to each page organismd can fill, keeping the Worker", async () => {
  expect(await navigation(page("AppInstances"))).toEqual([
    { href: "/", name: "Organism", current: false },
    { href: "/", name: "Back to Apps", current: false },
    { href: "/apps/shop?worker=shop-mailer", name: "Overview", current: false },
    { href: "/apps/shop/deploys?worker=shop-mailer", name: "Deploys", current: false },
    { href: "/apps/shop/metrics?worker=shop-mailer", name: "Metrics", current: false },
    { href: "/apps/shop/instances?worker=shop-mailer", name: "Instances 2", current: true },
    { href: "/apps/shop/json?worker=shop-mailer", name: "Status", current: false },
    { href: "/apps/shop/json/config?worker=shop-mailer", name: "Config", current: false },
  ]);
});

test("exactly the page being shown is current", async () => {
  for (const [tag, name] of [
    ["AppOverview", "Overview"],
    ["AppDeploys", "Deploys"],
    ["AppMetrics", "Metrics"],
    ["AppInstances", "Instances 2"],
    ["AppStatusJson", "Status"],
    ["AppConfigJson", "Config"],
  ] as const) {
    const current = (await navigation(page(tag))).filter((link) => link.current);
    expect(current.map((link) => link.name)).toEqual([name]);
  }
});

test("the sidebar says the figures are stale only while disconnected", async () => {
  const sidebar = (connected: boolean) =>
    renderView((h) =>
      Sidebar(h, {
        apps,
        page: undefined,
        feed: { snapshot: null, error: null, connected, updatedAt: 0 },
      }),
    );
  expect(await sidebar(true)).not.toContain("Reconnecting");
  const stale = await sidebar(false);
  expect(stale).toContain("Reconnecting");
  expect(stale).toContain("Last updated");
});
