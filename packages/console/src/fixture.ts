// A hand-written `GET /status` response covering the states the
// console must render. It keeps the private fields (`env`, `owner`,
// `managedBy`) the real daemon returns, so the Worker's redaction is exercised.
import type { CommittedConfig } from "./config.ts";

const MB = 1024 * 1024;

const node = (
  app: string,
  index: number,
  overrides: Record<string, unknown> = {},
  celld: Record<string, unknown> | undefined = {},
) => ({
  name: `${app}-${index}`,
  id: `${app}-${index}-${(index * 7919).toString(16).padStart(4, "0")}`,
  pid: 41000 + index * 13 + app.length * 101,
  publicPort: 18000 + index + app.length * 10,
  internalPort: 19000 + index + app.length * 10,
  running: true,
  healthy: true,
  exitCode: null,
  error: null,
  restarts: 0,
  memoryMb: 512,
  placementWeight: null,
  uptimeSeconds: 86_400 * 3 + index * 3_600,
  backoff: null,
  ...(celld === undefined
    ? {}
    : {
        celld: {
          ownedCells: 120 + index * 37,
          rssBytes: (180 + index * 41) * MB,
          version: "v7f3a91c2",
          error: null,
          ...celld,
        },
      }),
  ...overrides,
});

const app = (name: string, overrides: Record<string, unknown>) => ({
  name,
  hosts: [],
  owner: `{"stack":"${name}","stage":"prod"}`,
  managedBy: { stack: name, stage: "prod" },
  env: { OTEL_SERVICE_NAME: name, DATABASE_URL: "postgres://not-for-the-public" },
  deleting: false,
  cleanupError: null,
  nextCleanupRetry: null,
  cleanupRetryRemainingMs: null,
  version: "v7f3a91c2",
  converged: true,
  nodes: [],
  ...overrides,
});

/**
 * The fixture `GET /status` response `vite dev` serves.
 */
export const fixtureStatus = {
  id: "org-7c1e94b2",
  apps: [
    app("console-a41f", {
      hosts: ["console.trex-neon.ts.net"],
      version: "v0d1e2f3a",
      nodes: [node("console-a41f", 0, {}, { version: "v0d1e2f3a", ownedCells: 0 })],
    }),
    app("blog-91be", {
      hosts: ["blog.trex-neon.ts.net", "www.wyattjoh.ca"],
      memoryMb: 1024,
      version: "v5c88b014",
      nodes: [0, 1, 2].map((i) => node("blog-91be", i, {}, { version: "v5c88b014" })),
    }),
    app("shop-1c2d", {
      hosts: ["shop.trex-neon.ts.net"],
      version: "v3e0b7d55",
      nodes: [0, 1].map((i) => node("shop-1c2d", i, {}, { version: "v3e0b7d55" })),
    }),
    app("shop-8f3a", {
      hosts: ["shop.trex-neon.ts.net"],
      version: "v9a4c6e10",
      converged: false,
      nodes: [
        node("shop-8f3a", 0, { uptimeSeconds: 42 }, { version: "v9a4c6e10", ownedCells: 3 }),
        node(
          "shop-8f3a",
          1,
          { healthy: false, uptimeSeconds: 6 },
          { version: "v3e0b7d55", ownedCells: 0 },
        ),
      ],
    }),
    app("chat-07aa", {
      hosts: ["chat.trex-neon.ts.net"],
      placementWeight: 2,
      converged: false,
      nodes: [
        node("chat-07aa", 0, { restarts: 1 }, { ownedCells: 902, rssBytes: 1_210 * MB }),
        node(
          "chat-07aa",
          1,
          {
            running: false,
            healthy: false,
            exitCode: 134,
            error: "celld exited with status 134 (SIGABRT)",
            restarts: 4,
            uptimeSeconds: null,
            internalPort: null,
            backoff: { delayMs: 16_000, remainingMs: 9_400 },
          },
          undefined,
        ),
      ],
    }),
    app("metrics-55d0", {
      hosts: ["metrics.trex-neon.ts.net"],
      nodes: [
        node(
          "metrics-55d0",
          0,
          { healthy: false },
          {
            ownedCells: null,
            rssBytes: null,
            version: null,
            error: "GET /state: timed out after 2s",
          },
        ),
      ],
      converged: false,
    }),
    app("scratch-e2b9", {
      version: null,
      converged: false,
      nodes: [node("scratch-e2b9", 0, { internalPort: null, healthy: false }, undefined)],
    }),
    app("legacy-3310", {
      deleting: true,
      version: "v11aa22bb",
      converged: false,
      cleanupError: "deleting Prefix legacy-3310/: S3 DeleteObjects: 503 SlowDown",
      nextCleanupRetry: Date.now() + 47_000,
      cleanupRetryRemainingMs: 47_000,
    }),
  ],
  hostConflicts: [
    {
      host: "shop.trex-neon.ts.net",
      apps: ["shop-1c2d", "shop-8f3a"],
      winner: "shop-8f3a",
    },
  ],
};

const SECRETS = "__ORGANISM_SECRET_NAMES";

/**
 * Each committed App's raw Artifact `config`, in celld's `wrangler.json`
 * shapes, as `_organism/artifacts/<sha>.json` holds it. Var values are
 * deliberately sensitive-looking so the Worker's redaction shows.
 */
const fixtureConfigs: Record<string, { artifact: string; config: Record<string, unknown> }> = {
  "console-a41f": {
    artifact: "3f9c2a71d0e4b8c6",
    config: {
      assets: { binding: "ASSETS", directory: "./dist" },
      vars: { ORGANISM_URL: "http://10.0.0.4:7777" },
    },
  },
  "blog-91be": {
    artifact: "a1b2c3d4e5f60718",
    config: {
      assets: { binding: "ASSETS" },
      d1_databases: [{ binding: "DB", database_name: "blog-posts" }],
      r2_buckets: [{ binding: "MEDIA", bucket_name: "blog-media" }],
      kv_namespaces: [{ binding: "CACHE", id: "blog-render-cache" }],
      triggers: { crons: ["*/15 * * * *"] },
      vars: {
        SITE_URL: "https://www.wyattjoh.ca",
        __ORGANISM_JSON_FEATURES: '{"comments":false}',
        [SECRETS]: '["WEBMENTION_TOKEN"]',
      },
    },
  },
  "shop-1c2d": {
    artifact: "77e01f2a9bc34d55",
    config: {
      assets: { binding: "ASSETS" },
      d1_databases: [{ binding: "DB", database_name: "shop" }],
      kv_namespaces: [{ binding: "SESSIONS", id: "shop-sessions" }],
      durable_objects: { bindings: [{ name: "CART", class_name: "Cart" }] },
      migrations: [{ tag: "class:Cart", new_sqlite_classes: ["Cart"] }],
      vars: { [SECRETS]: '["STRIPE_SECRET_KEY"]' },
    },
  },
  "shop-8f3a": {
    artifact: "c0ffee12ab34cd56",
    config: {
      assets: { binding: "ASSETS" },
      d1_databases: [{ binding: "DB", database_name: "shop" }],
      kv_namespaces: [{ binding: "SESSIONS", id: "shop-sessions" }],
      r2_buckets: [{ binding: "RECEIPTS", bucket_name: "shop-receipts" }],
      durable_objects: {
        bindings: [
          { name: "CART", class_name: "Cart" },
          { name: "INVENTORY", class_name: "InventoryLock" },
        ],
      },
      migrations: [
        { tag: "class:Cart", new_sqlite_classes: ["Cart"] },
        { tag: "class:InventoryLock", new_sqlite_classes: ["InventoryLock"] },
      ],
      queues: {
        producers: [{ binding: "ORDERS", queue: "shop-orders" }],
        consumers: [
          {
            queue: "shop-orders",
            max_batch_size: 10,
            max_retries: 3,
            dead_letter_queue: "shop-orders-dlq",
          },
        ],
      },
      vars: {
        CURRENCY: "CAD",
        [SECRETS]: '["STRIPE_SECRET_KEY","STRIPE_WEBHOOK_SECRET"]',
      },
    },
  },
  "chat-07aa": {
    artifact: "5e5e5e0a0b0c0d0e",
    config: {
      assets: { binding: "ASSETS" },
      durable_objects: {
        bindings: [
          { name: "ROOMS", class_name: "Room" },
          { name: "SANDBOX", class_name: "CodeSandbox" },
        ],
      },
      containers: [
        {
          class_name: "CodeSandbox",
          image: "registry.trex-neon.ts.net/chat/sandbox:2026.10.1",
          instance_type: "standard-1",
          max_instances: 4,
        },
      ],
      migrations: [
        { tag: "class:Room", new_sqlite_classes: ["Room"] },
        { tag: "class:CodeSandbox", new_sqlite_classes: ["CodeSandbox"] },
      ],
      r2_buckets: [{ binding: "UPLOADS", bucket_name: "chat-uploads" }],
      queues: { producers: [{ binding: "MODERATION", queue: "chat-moderation" }] },
      vars: { [SECRETS]: '["OPENAI_API_KEY"]' },
    },
  },
  "metrics-55d0": {
    artifact: "0d0d0d0d1e1e1e1e",
    config: {
      d1_databases: [
        { binding: "DB", database_name: "metrics" },
        { binding: "ROLLUPS", database_name: "metrics-rollups" },
      ],
      queues: {
        producers: [{ binding: "INGEST", queue: "metrics-ingest" }],
        consumers: [{ queue: "metrics-ingest", max_batch_size: 100, max_retries: 5 }],
      },
      triggers: { crons: ["0 * * * *", "0 3 * * *"] },
      vars: { RETENTION_DAYS: "30", __ORGANISM_JSON_BUCKETS: "[60,3600,86400]" },
    },
  },
  "legacy-3310": {
    artifact: "11aa22bb33cc44dd",
    config: {
      assets: { binding: "ASSETS" },
      kv_namespaces: [{ binding: "PAGES", id: "legacy-pages" }],
    },
  },
};

/**
 * The fixture's `GET /apps/{name}/config` body for `name`, or `undefined`
 * when no such App exists.
 */
export const fixtureCommittedConfig = (name: string): CommittedConfig | undefined => {
  const app = fixtureStatus.apps.find((candidate) => candidate.name === name);
  if (!app) return undefined;
  const committed = app.version ? fixtureConfigs[name] : undefined;
  return {
    app: name,
    version: app.version,
    artifact: committed?.artifact ?? null,
    config: committed?.config ?? null,
  };
};
