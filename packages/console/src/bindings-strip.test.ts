import { expect, test } from "bun:test";
import * as Effect from "effect/Effect";
import { publicAppWorkers, publicStatus } from "./api.ts";
import { BindingsStrip } from "./bindings-strip.ts";
import { ConfigState } from "./data.ts";
import { fixtureCommittedWorkers, fixtureStatus } from "./fixture.ts";
import { renderView } from "./render.test-util.ts";

// Renders the strip for a fixture App as a viewer receives it.
const render = (name: string) => {
  const app = Effect.runSync(publicStatus(fixtureStatus)).apps.find((app) => app.name === name);
  const committed = fixtureCommittedWorkers(name);
  if (app === undefined || committed === undefined) throw new Error(`no fixture App ${name}`);
  const data = Effect.runSync(publicAppWorkers(committed));
  return renderView((h) =>
    BindingsStrip(h, { props: { app, config: ConfigState.Ready({ data }) } }),
  );
};

const decode = (text: string) =>
  text
    .replaceAll("&lt;", "<")
    .replaceAll("&gt;", ">")
    .replaceAll("&quot;", '"')
    .replaceAll("&#x27;", "'")
    .replaceAll("&amp;", "&");

// Every visible text run, in document order.
const texts = (markup: string) =>
  markup
    .split(/<[^>]+>/)
    .map((text) => decode(text).trim())
    .filter((text) => text !== "");

// The visible text of each labelled region, by its accessible name. Regions
// are siblings, so each runs until the next one starts.
const regions = (markup: string) => {
  const parts = markup.split(/<section aria-label="([^"]*)"/);
  const found: Record<string, string[]> = {};
  for (let i = 1; i < parts.length; i += 2) {
    const rest = parts[i + 1]!;
    found[decode(parts[i]!)] = texts(rest.slice(rest.indexOf(">") + 1));
  }
  return found;
};

test("a single-Worker App renders its triggers, Worker and bindings as before", async () => {
  const markup = await render("blog-91be");
  expect(texts(markup)).toEqual([
    "Crons",
    "1",
    "Queues",
    "0",
    "Worker",
    "3 Instances",
    "Deployment",
    "Version",
    "v5c88b014",
    "Converged",
    "Yes",
    "Instances · 3/3 ready",
    "0",
    "3d 0h · 150 MiB",
    "1",
    "3d 1h · 185 MiB",
    "2",
    "3d 2h · 220 MiB",
    "Bindings",
    "7",
    "D1 database",
    "DB",
    "blog-posts",
    "R2 bucket",
    "MEDIA",
    "blog-media",
    "KV namespace",
    "CACHE",
    "blog-render-cache",
    "Assets",
    "ASSETS",
    "static assets",
    "Environment",
    "SITE_URL",
    "var",
    "FEATURES",
    "JSON",
    "WEBMENTION_TOKEN",
    "brokered secret",
  ]);
  expect(regions(markup)).toEqual({});
});

test("a routed App renders one card per Worker, holding that Worker's own bindings", async () => {
  const cards = regions(await render("store-4b7e"));
  expect(Object.keys(cards)).toEqual([
    "Worker organism-router",
    "Worker store-4b7e",
    "Worker store-api",
    "Worker store-email",
  ]);
  expect(cards["Worker organism-router"]).toEqual([
    "organism-router",
    "Router",
    "Infrastructure",
    "2",
    "Worker Services",
    "Primary Worker",
    "store-4b7e",
    "Worker Service",
    "store-api",
  ]);
  expect(cards["Worker store-4b7e"]).toEqual([
    "store-4b7e",
    "Primary Worker",
    "7",
    "Crons",
    "*/5 * * * *",
    "KV namespace",
    "SESSIONS",
    "store-sessions",
    "Queue producer",
    "MAIL",
    "store-mail",
    "to store-email",
    "Assets",
    "ASSETS",
    "static assets",
    "Environment",
    "PUBLIC_URL",
    "var",
    "FLAGS",
    "JSON",
    "Service binding",
    "API",
    "store-api",
  ]);
  expect(cards["Worker store-api"]).toEqual([
    "store-api",
    "Member Worker",
    "5",
    "D1 database",
    "DB",
    "store",
    "KV namespace",
    "PRICES",
    "store-prices",
    "Durable Object",
    "CHECKOUT",
    "Checkout",
    "Environment",
    "STRIPE_SECRET_KEY",
    "brokered secret",
    "Service binding",
    "EMAIL",
    "store-email",
    "entrypoint Receipts",
  ]);
  expect(cards["Worker store-email"]).toEqual([
    "store-email",
    "Member Worker",
    "5",
    "Crons",
    "0 9 * * *",
    "Queue consumer",
    "store-mail",
    "from store-4b7e · dead letters → store-mail-dlq",
    "R2 bucket",
    "TEMPLATES",
    "store-email-templates",
    "Environment",
    "FROM_ADDRESS",
    "var",
    "SMTP_PASSWORD",
    "brokered secret",
  ]);
});

test("a routed App draws each cron on the Worker that declares it, never on the router", async () => {
  const markup = await render("store-4b7e");
  const cards = regions(markup);
  expect(cards["Worker store-4b7e"]?.slice(0, 6)).toEqual([
    "store-4b7e",
    "Primary Worker",
    "7",
    "Crons",
    "*/5 * * * *",
    "KV namespace",
  ]);
  expect(cards["Worker store-email"]?.slice(0, 5)).toEqual([
    "store-email",
    "Member Worker",
    "5",
    "Crons",
    "0 9 * * *",
  ]);
  expect(cards["Worker organism-router"]).not.toContain("Crons");
  // Each cron shows once, on its Worker; the App has no trigger column.
  expect(texts(markup).filter((text) => text === "*/5 * * * *")).toHaveLength(1);
  expect(texts(markup).filter((text) => text === "0 9 * * *")).toHaveLength(1);
  expect(texts(markup)[0]).toBe("Fleet");
});

test("a routed App connects a queue's producer to its consumer on another Worker", async () => {
  const cards = regions(await render("store-4b7e"));
  const producer = cards["Worker store-4b7e"]!;
  const at = producer.indexOf("Queue producer");
  expect(producer.slice(at, at + 4)).toEqual([
    "Queue producer",
    "MAIL",
    "store-mail",
    "to store-email",
  ]);
  const consumer = cards["Worker store-email"]!;
  const from = consumer.indexOf("Queue consumer");
  expect(consumer.slice(from, from + 3)).toEqual([
    "Queue consumer",
    "store-mail",
    "from store-4b7e · dead letters → store-mail-dlq",
  ]);
  expect(cards["Worker store-api"]).not.toContain("Queue consumer");
});

test("a multi-Worker App committed without a router shows every Worker", async () => {
  const markup = await render("jobs-2d9c");
  const cards = regions(markup);
  expect(Object.keys(cards)).toEqual(["Worker jobs-2d9c", "Worker jobs-runner"]);
  expect(cards["Worker jobs-2d9c"]?.slice(0, 2)).toEqual(["jobs-2d9c", "Primary Worker"]);
  expect(cards["Worker jobs-runner"]).toContain("jobs");
  expect(cards["Worker jobs-runner"]).not.toContain("jobs-state");
  expect(cards["Worker jobs-2d9c"]?.slice(3, 5)).toEqual(["Crons", "*/1 * * * *"]);
  expect(cards["Worker jobs-runner"]).not.toContain("Crons");
  expect(cards["Worker jobs-runner"]?.slice(3, 6)).toEqual([
    "Queue consumer",
    "jobs-pending",
    "from jobs-2d9c",
  ]);
  expect(cards["Worker jobs-2d9c"]).toContain("to jobs-runner");
  expect(texts(markup)[0]).toBe("Fleet");
});

// The visible rows of a Worker card's section, from its label to the next
// section's.
const section = (card: string[] | undefined, label: string, rows: number) => {
  const at = card?.indexOf(label) ?? -1;
  return at < 0 ? [] : card!.slice(at, at + 1 + rows);
};

test("a routed App labels each service binding between its Workers, with its entrypoint", async () => {
  const cards = regions(await render("store-4b7e"));
  expect(section(cards["Worker store-4b7e"], "Service binding", 2)).toEqual([
    "Service binding",
    "API",
    "store-api",
  ]);
  expect(section(cards["Worker store-api"], "Service binding", 3)).toEqual([
    "Service binding",
    "EMAIL",
    "store-email",
    "entrypoint Receipts",
  ]);
});

test("a routed App's router sends requests to the primary Worker and its Worker Services, as infrastructure", async () => {
  const markup = await render("store-4b7e");
  const router = regions(markup)["Worker organism-router"];
  expect(router?.slice(0, 4)).toEqual(["organism-router", "Router", "Infrastructure", "2"]);
  // The router names the primary Worker by its own script.
  expect(section(router, "Worker Services", 4)).toEqual([
    "Worker Services",
    "Primary Worker",
    "store-4b7e",
    "Worker Service",
    "store-api",
  ]);
  // A member reached only by another Worker has no Worker Service, and the
  // router's reserved bindings are never shown as the App's own.
  expect(router).not.toContain("store-email");
  expect(router).not.toContain("Service binding");
  expect(texts(markup).some((text) => text.includes("__ORGANISM"))).toBe(false);
});

test("a service binding resolves the primary Worker by its script, and draws an unknown target unresolved", async () => {
  const cards = regions(await render("jobs-2d9c"));
  expect(section(cards["Worker jobs-runner"], "Service binding", 5)).toEqual([
    "Service binding",
    "JOBS",
    "jobs-2d9c",
    "NOTIFY",
    "jobs-notifier",
    "no such Worker",
  ]);
  expect(section(cards["Worker jobs-2d9c"], "Service binding", 2)).toEqual([
    "Service binding",
    "RUNNER",
    "jobs-runner",
  ]);
});
