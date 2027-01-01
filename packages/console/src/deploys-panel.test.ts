import { expect, test } from "bun:test";
import type { DeploysState } from "./data.ts";
import type { Deploy } from "./deploys.ts";
import { DeploysView } from "./deploys-panel.ts";
import { renderView } from "./render.test-util.ts";

const commit = "0123456789abcdef0123456789abcdef01234567";

const deploy = (overrides: Partial<Deploy> = {}): Deploy => ({
  time: Date.UTC(2026, 9, 14, 18, 30, 5),
  version: "v2d289ca3",
  stage: "prod",
  changed: [{ script: "shop-mailer-prod-p3rr66xq2k", removed: false }],
  recovered: false,
  source: { commit, repository: "https://code.example/o/r" },
  ...overrides,
});

const view = (deploys: DeploysState | null) =>
  renderView((h) => DeploysView(h, { app: "shop", deploys }));

const ready = (...deploys: Deploy[]) => view({ state: "ready", deploys });

const text = (markup: string) =>
  markup
    .replace(/<[^>]+>/g, " ")
    .replace(/\s+/g, " ")
    .trim();

const hrefs = (markup: string) => [...markup.matchAll(/href="([^"]*)"/g)].map(([, href]) => href);

test("a deploy shows its time, Version, stage, changed Workers and commit link", async () => {
  const markup = await ready(deploy());
  for (const word of ["Oct 14, 2026", "18:30", "v2d289ca3", "prod", "mailer", "0123456"]) {
    expect(text(markup)).toContain(word);
  }
  expect(hrefs(markup)).toEqual([`https://code.example/o/r/commit/${commit}`]);
  expect(markup).toContain('rel="noreferrer"');
  expect(markup).toContain('aria-label="Copy Version v2d289ca3"');
});

test("an address that isn't https without credentials is never a link", async () => {
  for (const repository of [
    "javascript:alert(1)",
    "http://code.example/o/r",
    "https://user:secret@code.example/o/r",
    "https:/code.example",
    "not a url",
  ]) {
    const markup = await ready(deploy({ source: { commit, repository } }));
    expect(hrefs(markup)).toEqual([]);
    expect(text(markup)).toContain("0123456");
  }
});

test("removed Workers, no change, a recovered deploy and no commit read clearly", async () => {
  const removed = await ready(deploy({ changed: [{ script: "shop-api", removed: true }] }));
  expect(text(removed)).toContain("shop-api (removed)");
  const bare = text(
    await ready({
      time: deploy().time,
      version: "v1",
      changed: [],
      recovered: true,
    }),
  );
  expect(bare).toContain("No Worker changed");
  expect(bare).toContain("No commit");
  expect(bare).toContain("No stage");
  expect(bare).toContain("organismd restarted before recording this deploy");
});

test("loading, empty, unsupported and failed histories each say so", async () => {
  expect(text(await view(null))).toBe("Loading deploys…");
  expect(text(await ready())).toBe(
    "No deploys recorded yet. History starts with this App's next deploy.",
  );
  expect(text(await view({ state: "unsupported", deploys: [] }))).toBe(
    "This organismd doesn't record deploys. Upgrade it to see this App's history.",
  );
  expect(text(await view({ state: "failed", deploys: [] }))).toBe(
    "Couldn't read deploy history. Retrying.",
  );
});
