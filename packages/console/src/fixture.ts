// A hand-written `GET /status` response covering the states the
// console must render. It keeps the private fields (`env`, `owner`,
// `managedBy`) the real daemon returns, so the Worker's redaction is exercised.
import type { CommittedWorkers } from "./config.ts";
import type { WorkerRole } from "./status.ts";
import type { LogLine } from "./messages.ts";
import { BINS, NO_RANGE, OVERSIZED, type MetricsRange } from "./metrics.ts";

const MiB = 1024 * 1024;

const instance = (
  app: string,
  index: number,
  overrides: Record<string, unknown> = {},
  cgroup: Record<string, unknown> | null = {},
  version = "v7f3a91c2",
) => ({
  name: String(index),
  id: `${app}.${index}`,
  pid: 41000 + index * 13 + app.length * 101,
  publicPort: 18000 + index * 2 + app.length * 10,
  running: true,
  ready: true,
  health: "ready",
  version,
  exitCode: null,
  error: null,
  restarts: 0,
  memoryMb: 512,
  uptimeSeconds: 86_400 * 3 + index * 3_600,
  backoff: null,
  cgroup:
    cgroup === null
      ? null
      : {
          memoryCurrentBytes: (150 + index * 35) * MiB,
          memoryPeakBytes: (180 + index * 41) * MiB,
          oomKills: 0,
          cpuPercent: 2.4 + index * 1.3,
          ...cgroup,
        },
  ...overrides,
});

const SECRETS = "__ORGANISM_SECRET_NAMES";

type RawWorker = {
  role: WorkerRole;
  script: string;
  artifact: string;
  config: Record<string, unknown>;
};

/**
 * Each single-Worker App's raw Artifact `config`, in `wrangler.json`
 * shapes, as `_organism/artifacts/<sha>.json` holds it. Var values are
 * deliberately sensitive-looking so the Worker's redaction shows.
 */
const singleWorkerConfigs: Record<string, { artifact: string; config: Record<string, unknown> }> = {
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
        SITE_URL: "https://www.example.com",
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
  "docs-6b1f": {
    artifact: "d0c5d0c5a1a1b2b2",
    config: {
      assets: { binding: "ASSETS" },
      kv_namespaces: [{ binding: "SEARCH", id: "docs-search" }],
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

const ROUTES = "__ORGANISM_ROUTES";

/**
 * Every committed App's Workers in deploy order, as organismd's
 * `GET /apps/{name}/workers` lists them: each single-Worker App as its
 * primary Worker, plus a routed multi-Worker App (its members, the primary Worker, then
 * `organism-router`) and one committed without a router.
 */
const fixtureWorkers: Record<string, RawWorker[]> = {
  ...Object.fromEntries(
    Object.entries(singleWorkerConfigs).map(([name, { artifact, config }]) => [
      name,
      [{ role: "primary", script: name, artifact, config }],
    ]),
  ),
  "store-4b7e": [
    {
      role: "member",
      script: "store-api",
      artifact: "a7a7a7a70b0b0b0b",
      config: {
        d1_databases: [{ binding: "DB", database_name: "store" }],
        kv_namespaces: [{ binding: "PRICES", id: "store-prices" }],
        durable_objects: { bindings: [{ name: "CHECKOUT", class_name: "Checkout" }] },
        migrations: [{ tag: "class:Checkout", new_sqlite_classes: ["Checkout"] }],
        services: [{ binding: "EMAIL", service: "store-email", entrypoint: "Receipts" }],
        vars: { [SECRETS]: '["STRIPE_SECRET_KEY"]' },
      },
    },
    {
      role: "member",
      script: "store-email",
      artifact: "e3e3e3e34f4f4f4f",
      config: {
        r2_buckets: [{ binding: "TEMPLATES", bucket_name: "store-email-templates" }],
        queues: {
          consumers: [
            { queue: "store-mail", max_batch_size: 25, dead_letter_queue: "store-mail-dlq" },
          ],
        },
        triggers: { crons: ["0 9 * * *"] },
        vars: { FROM_ADDRESS: "orders@store.example", [SECRETS]: '["SMTP_PASSWORD"]' },
      },
    },
    {
      role: "primary",
      script: "store-4b7e",
      artifact: "b5b5b5b56c6c6c6c",
      config: {
        assets: { binding: "ASSETS" },
        kv_namespaces: [{ binding: "SESSIONS", id: "store-sessions" }],
        queues: { producers: [{ binding: "MAIL", queue: "store-mail" }] },
        services: [{ binding: "API", service: "store-api" }],
        triggers: { crons: ["*/5 * * * *"] },
        vars: { PUBLIC_URL: "https://store.example", __ORGANISM_JSON_FLAGS: '{"beta":true}' },
      },
    },
    {
      role: "router",
      script: "organism-router",
      artifact: "f00df00d12121212",
      config: {
        services: [
          { binding: "__ORGANISM_WORKER_0", service: "store-4b7e" },
          { binding: "__ORGANISM_WORKER_1", service: "store-api" },
          {
            binding: "__ORGANISM_SCHEDULED_0",
            service: "store-email",
            entrypoint: "__OrganismScheduled",
          },
          {
            binding: "__ORGANISM_SCHEDULED_1",
            service: "store-4b7e",
            entrypoint: "__OrganismScheduled",
          },
        ],
        vars: {
          [ROUTES]: JSON.stringify({
            defaultScript: "__ORGANISM_WORKER_0",
            services: { api: "__ORGANISM_WORKER_1" },
            crons: { "*/5 * * * *": ["store-4b7e"], "0 9 * * *": ["store-email"] },
            scheduled: {
              "store-email": "__ORGANISM_SCHEDULED_0",
              "store-4b7e": "__ORGANISM_SCHEDULED_1",
            },
          }),
        },
        triggers: { crons: ["*/5 * * * *", "0 9 * * *"] },
      },
    },
  ],
  // A routed Mailer → Greeter → API App for exploring Worker focus.
  sample: [
    {
      role: "member",
      script: "organismsample-mailer-dev-p3rr66xq2k",
      artifact: "5a5a5a5a6b6b6b6b",
      config: {
        r2_buckets: [{ binding: "Outbox", bucket_name: "organismsample-outbox-dev-9k2m" }],
        queues: {
          producers: [{ binding: "Jobs", queue: "organismsample-jobs-dev-355hfdmmilzsi2at" }],
        },
        triggers: { crons: ["*/30 * * * *"] },
      },
    },
    {
      role: "member",
      script: "organismsample-greeter-dev-x81vq0fz3c",
      artifact: "7c7c7c7c8d8d8d8d",
      config: {
        kv_namespaces: [{ binding: "Greetings", id: "OrganismSampleGreetings" }],
        services: [{ binding: "Mailer", service: "organismsample-mailer-dev-p3rr66xq2k" }],
        triggers: { crons: ["0 * * * *"] },
      },
    },
    {
      role: "primary",
      script: "organismsample-api-dev-omk2uz4mog",
      artifact: "9e9e9e9eafafafaf",
      config: {
        d1_databases: [{ binding: "Db", database_name: "OrganismSampleDb" }],
        r2_buckets: [
          { binding: "Files", bucket_name: "organismsample-files-dev-4hq1" },
          { binding: "Outbox", bucket_name: "organismsample-outbox-dev-9k2m" },
        ],
        kv_namespaces: [{ binding: "Cache", id: "OrganismSampleCache" }],
        durable_objects: { bindings: [{ name: "Counter", class_name: "Counter" }] },
        migrations: [{ tag: "class:Counter", new_sqlite_classes: ["Counter"] }],
        queues: {
          consumers: [
            {
              queue: "organismsample-jobs-dev-355hfdmmilzsi2at",
              max_batch_size: 10,
              dead_letter_queue: "organismsample-jobsdlq-dev-omk2uz4mog",
            },
            { queue: "organismsample-jobsdlq-dev-omk2uz4mog", max_batch_size: 10 },
          ],
        },
        services: [{ binding: "Greeter", service: "organismsample-greeter-dev-x81vq0fz3c" }],
        triggers: { crons: ["0 0 * * *"] },
      },
    },
    {
      role: "router",
      script: "organism-router",
      artifact: "abababab01010101",
      config: {
        services: [
          { binding: "__ORGANISM_WORKER_0", service: "organismsample-api-dev-omk2uz4mog" },
          { binding: "__ORGANISM_WORKER_1", service: "organismsample-greeter-dev-x81vq0fz3c" },
        ],
        vars: {
          [ROUTES]: JSON.stringify({
            primary: "__ORGANISM_WORKER_0",
            services: { "sample-greeter": "__ORGANISM_WORKER_1" },
            crons: {},
            scheduled: {},
          }),
        },
        triggers: { crons: ["*/30 * * * *", "0 * * * *", "0 0 * * *"] },
      },
    },
  ],
  "jobs-2d9c": [
    {
      role: "member",
      script: "jobs-runner",
      artifact: "1a1a1a1a2b2b2b2b",
      config: {
        d1_databases: [{ binding: "DB", database_name: "jobs" }],
        queues: { consumers: [{ queue: "jobs-pending", max_batch_size: 5, max_retries: 10 }] },
        // The primary Worker, and a Worker no Commit deploys.
        services: [
          { binding: "JOBS", service: "jobs-2d9c" },
          { binding: "NOTIFY", service: "jobs-notifier" },
        ],
        vars: { [SECRETS]: '["RUNNER_TOKEN"]' },
      },
    },
    {
      role: "primary",
      script: "jobs-2d9c",
      artifact: "3c3c3c3c4d4d4d4d",
      config: {
        kv_namespaces: [{ binding: "STATE", id: "jobs-state" }],
        queues: { producers: [{ binding: "PENDING", queue: "jobs-pending" }] },
        services: [{ binding: "RUNNER", service: "jobs-runner" }],
        triggers: { crons: ["*/1 * * * *"] },
        vars: { MAX_ATTEMPTS: "10" },
      },
    },
  ],
};

// Where Workers are exposed, by script; any other is reached only from
// within its App.
const tailnet = (label: string) => ({
  service: {
    service: `svc:${label}`,
    url: `https://${label}.example.ts.net`,
    state: "active",
    error: null,
    tags: ["tag:organism"],
  },
});
const fixtureExposure: Record<string, object> = {
  ...Object.fromEntries(Object.keys(singleWorkerConfigs).map((name) => [name, tailnet(name)])),
  "store-4b7e": {
    ...tailnet("store-4b7e"),
    public: { hostnames: ["store.example"], urls: ["https://store.example"] },
  },
  "store-api": tailnet("store-api"),
  "organismsample-api-dev-omk2uz4mog": {
    ...tailnet("sample-api"),
    public: { hostnames: ["sample.example"], urls: ["https://sample.example"] },
  },
  "jobs-2d9c": tailnet("jobs-2d9c"),
};

const app = (name: string, overrides: Record<string, unknown>) => {
  const instances = (overrides["instances"] ?? []) as { ready: boolean }[];
  return {
    ...appBase(name),
    instances,
    instanceHealth: {
      ready: instances.filter((instance) => instance.ready).length,
      total: instances.length,
    },
    ...overrides,
  };
};

const appBase = (name: string) => ({
  name,
  owner: `{"stack":"${name}","stage":"prod"}`,
  managedBy: { stack: name, stage: "prod" },
  // `blog-91be` turned it off.
  recordRequests: name !== "blog-91be",
  // `console-a41f` is not measured yet.
  ...(name === "console-a41f"
    ? {}
    : { storageUse: { bytes: name.length * 7 * 1024 * 1024, measuredAt: Date.UTC(2026, 0, 1) } }),
  env: { OTEL_SERVICE_NAME: name, DATABASE_URL: "postgres://not-for-the-public" },
  deleting: false,
  cleanupError: null,
  nextCleanupRetry: null,
  cleanupRetryRemainingMs: null,
  version: "v7f3a91c2",
  artifact: fixtureWorkers[name]?.at(-1)?.artifact ?? null,
  workers: (fixtureWorkers[name] ?? []).map(({ role, script, artifact }) => ({
    role,
    script,
    artifact,
    ...fixtureExposure[script],
  })),
  converged: true,
});

/**
 * The fixture `GET /status` response `vite dev` serves.
 */
export const fixtureStatus = {
  id: "org-7c1e94b2",
  apps: [
    app("console-a41f", {
      version: "v0d1e2f3a",
      instances: [instance("console-a41f", 0, {}, {}, "v0d1e2f3a")],
    }),
    app("blog-91be", {
      memoryMb: 1024,
      version: "v5c88b014",
      instances: [0, 1, 2].map((i) => instance("blog-91be", i, {}, {}, "v5c88b014")),
    }),
    app("shop-1c2d", {
      version: "v3e0b7d55",
      instances: [0, 1].map((i) => instance("shop-1c2d", i, {}, {}, "v3e0b7d55")),
    }),
    app("shop-8f3a", {
      version: "v9a4c6e10",
      converged: false,
      instances: [
        instance("shop-8f3a", 0, { uptimeSeconds: 42 }, {}, "v9a4c6e10"),
        instance(
          "shop-8f3a",
          1,
          { ready: false, health: "not ready", uptimeSeconds: 6 },
          {},
          "v3e0b7d55",
        ),
      ],
    }),
    // A Roll: the new Instance is ready beside the one it replaces.
    app("docs-6b1f", {
      version: "v6b1f0c22",
      converged: false,
      instances: [
        instance("docs-6b1f", 7, {}, {}, "v5a0e9b11"),
        instance("docs-6b1f", 8, { uptimeSeconds: 12 }, {}, "v6b1f0c22"),
      ],
    }),
    app("chat-07aa", {
      converged: false,
      instances: [
        instance(
          "chat-07aa",
          0,
          { restarts: 1, memoryMb: 1_365 },
          {
            memoryCurrentBytes: 1_380 * MiB,
            memoryPeakBytes: 1_410 * MiB,
            cpuPercent: 186.4,
            oomKills: 1,
          },
        ),
        instance(
          "chat-07aa",
          1,
          {
            running: false,
            ready: false,
            health: "backoff",
            exitCode: 137,
            exitReason: "oom",
            error: "workerd exited with signal: 9 (SIGKILL)",
            restarts: 4,
            uptimeSeconds: null,
            backoff: { delayMs: 16_000, remainingMs: 9_400 },
          },
          { memoryCurrentBytes: 0, memoryPeakBytes: 1_365 * MiB, oomKills: 1, cpuPercent: null },
        ),
      ],
    }),
    app("metrics-55d0", {
      instances: [
        instance("metrics-55d0", 0, { ready: false, health: "not ready" }, { cpuPercent: null }),
      ],
      converged: false,
    }),
    app("store-4b7e", {
      version: "v2d4f6a8c",
      instances: [0, 1].map((i) => instance("store-4b7e", i, {}, {}, "v2d4f6a8c")),
    }),
    app("jobs-2d9c", {
      version: "v8e6c4a20",
      instances: [instance("jobs-2d9c", 0, {}, {}, "v8e6c4a20")],
    }),
    app("sample", {
      version: "v2d289ca3",
      instances: [instance("sample", 0, {}, {}, "v2d289ca3")],
    }),
    app("scratch-e2b9", {
      version: null,
      converged: false,
      instances: [instance("scratch-e2b9", 0, { ready: false, health: "starting" }, null)],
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
};

/**
 * The fixture's `GET /apps/{name}/workers` body for `name`, or `undefined`
 * when no such App exists.
 */
export const fixtureCommittedWorkers = (name: string): CommittedWorkers | undefined => {
  const app = fixtureStatus.apps.find((candidate) => candidate.name === name);
  if (!app) return undefined;
  return {
    app: name,
    version: app.version,
    workers: app.version ? (fixtureWorkers[name] ?? []) : [],
  };
};

const HOUR = 3_600_000;

/**
 * The fixture's `GET /apps/{name}/deploys` body for `name`, newest first, the
 * newest at `now` minus an hour, or `undefined` for the App standing in for
 * an organismd without the route. `sample` covers every kind of entry, then a
 * month of others, some minutes apart; `blog-91be` has as many as organismd
 * keeps, all within nine days; `docs-6b1f` deploys over its three.
 */
export const fixtureDeploys = (name: string, now: number) => {
  if (name === "legacy-3310") return undefined;
  if (name === "scratch-e2b9") return { app: name, deploys: [] };
  const workers = (fixtureWorkers[name] ?? []).map(({ role, script, artifact }) => ({
    role,
    script,
    artifact,
  }));
  const version = fixtureStatus.apps.find((app) => app.name === name)?.version ?? "v7f3a91c2";
  const all = workers.map(({ script }) => script);
  const commit = (seed: string) => seed.repeat(40).slice(0, 40);
  const repository = "https://git.example/demo/sample";
  const entry = (hoursAgo: number, overrides: Record<string, unknown>) => ({
    time: now - hoursAgo * HOUR,
    generation: 100 - hoursAgo,
    version,
    stack: name,
    stage: "prod",
    workers,
    changed: all,
    ...overrides,
  });
  // A deploy no stack manages names neither.
  const unstaged = (deploy: object) =>
    Object.fromEntries(
      Object.entries(deploy).filter(([key]) => key !== "stack" && key !== "stage"),
    );
  if (name === "blog-91be") {
    return {
      app: name,
      deploys: Array.from({ length: 50 }, (_, i) =>
        // The same Version deployed again now and then.
        entry(1 + i * 4, { version: `vb${String(Math.floor(i / 2)).padStart(7, "0")}` }),
      ),
    };
  }
  if (name === "docs-6b1f") {
    return {
      app: name,
      deploys: [
        entry(1, {}),
        entry(30, { version: "v5a0e9b11" }),
        entry(70, { version: "v5a0e9b11" }),
      ],
    };
  }
  if (name !== "sample") {
    return {
      app: name,
      deploys: [entry(1, { source: { commit: commit("4"), repository } })],
    };
  }
  return {
    app: name,
    deploys: [
      entry(1, { changed: all.slice(2, 3), source: { commit: commit("a1f3c9d"), repository } }),
      entry(5, {
        version: "v91c0de44",
        changed: [all[0], "organismsample-thumbnailer-dev-k2j4h6g8f0"],
        source: { commit: commit("b7"), repository },
      }),
      entry(26, { version: "v7ab31e02", changed: [], source: { commit: commit("c4") } }),
      entry(50, { version: "v5510ffd9", stage: "preview", recovered: true }),
      entry(74, {
        version: "v40be7c11",
        source: { commit: commit("d9"), repository: "http://git.example/demo/sample" },
      }),
      unstaged(entry(98, { version: "v1188aa00" })),
      ...OLDER_DEPLOYS.map(([hoursAgo, older]) => entry(hoursAgo, { version: older })),
    ],
  };
};

/**
 * The history once a deploy arrives, made at `now`, on the fixture's page
 * opened at `opened`, whose entries keep their times.
 */
export const fixtureNextDeploy = (name: string, opened: number, now: number) => {
  const before = fixtureDeploys(name, opened);
  const newest = before?.deploys[0];
  if (before === undefined || newest === undefined) return before;
  return {
    app: name,
    deploys: [
      {
        ...newest,
        time: now,
        generation: newest.generation + 1,
        version: "vf00dcafe",
        source: { commit: "e".repeat(40), repository: "https://git.example/demo/sample" },
      },
      ...before.deploys,
    ],
  };
};

// `sample`'s older deploys, by hours ago: bursts of them, and one Version
// deployed twice.
const OLDER_DEPLOYS = [
  [200, "v40be7c11"],
  [200.4, "v5510ffd9"],
  [201, "v40be7c11"],
  [203, "v91c0de44"],
  [330, "v1188aa00"],
  [455, "v0c11d2e3"],
  [455.2, "v0c11d2e3"],
  [458, "v1188aa00"],
  [560, "v0c11d2e3"],
  [690, "v0c11d2e3"],
] as const;

// What the fixture's Workers print, in turn.
const SAMPLE_LOGS: { level: LogLine["level"]; message: (script: string) => string }[] = [
  { level: "log", message: (script) => `${script} answered GET / 200 in 4ms` },
  { level: "info", message: (script) => `${script} is handling a queue batch of 3` },
  { level: "log", message: (script) => `${script} answered GET /api/posts 200 in 12ms` },
  { level: "warn", message: (script) => `${script} ran a slow query: 840ms` },
  {
    level: "error",
    message: (script) => `${script}: TypeError: Cannot read properties of undefined (reading 'id')`,
  },
  { level: "log", message: (script) => `${script} missed the cache for /api/posts/42` },
];

// What the fixture's Nodes print, in turn, no Worker's.
const NODE_LOGS: { level: LogLine["level"]; message: string }[] = [
  { level: "info", message: "organismd::supervisor: node health check passed" },
  { level: "warn", message: "organismd::supervisor: node restart backoff elapsed" },
];

/**
 * The `n`th sample log line of App `name`'s first Node, printed at `ts`,
 * as `GET /apps/{name}/logs` streams one: its Workers (all but the router,
 * which tags nothing) and its Node take turns.
 */
export const fixtureLogLine = (
  name: string,
  n: number,
  ts: number,
  workers: readonly { role: string; script: string }[] = fixtureWorkers[name] ?? [],
): LogLine => {
  const scripts = workers
    .filter((worker) => worker.role !== "router")
    .map((worker) => worker.script);
  const speakers = [...scripts, null];
  const worker = speakers[n % speakers.length] ?? null;
  const turn = Math.floor(n / speakers.length);
  const { level, message } =
    worker === null
      ? NODE_LOGS[turn % NODE_LOGS.length]!
      : (({ level, message }) => ({ level, message: message(worker) }))(
          SAMPLE_LOGS[turn % SAMPLE_LOGS.length]!,
        );
  return { ts, node: `${name}.0`, stream: "stdout", level, worker, message };
};

// A figure between 0 and 1 that is the same for the same `parts`.
const noise = (...parts: (string | number)[]) => {
  let hash = 2_166_136_261;
  for (const char of parts.join(":")) hash = Math.imul(hash ^ char.charCodeAt(0), 16_777_619);
  return (hash >>> 0) / 2 ** 32;
};

// `count` requests split by `shares`, the first taking what rounding leaves.
const split = (count: number, shares: readonly (readonly [string, number])[]) => {
  const parts = shares.slice(1).map(([name, share]) => [name, Math.floor(count * share)] as const);
  const rest = count - parts.reduce((sum, [, part]) => sum + part, 0);
  const first = shares[0]?.[0] ?? "";
  return Object.fromEntries([[first, rest] as const, ...parts].filter(([, part]) => part > 0));
};

type Traffic = {
  worker: string;
  /** Versions in turn over the range, oldest first. */
  versions: readonly string[];
  perMinute: number;
  triggers: readonly (readonly [string, number])[];
  /** The bucket most durations fall around. */
  bucket: number;
  errorShare: number;
};

const traffic = (
  worker: string,
  versions: readonly string[],
  overrides: Partial<Traffic> = {},
): Traffic => ({
  worker,
  versions,
  perMinute: 30,
  triggers: [["http", 1]],
  bucket: 92,
  errorShare: 0.004,
  ...overrides,
});

const fixtureTraffic = (name: string): Traffic[] => {
  const version = fixtureStatus.apps.find((app) => app.name === name)?.version ?? "v7f3a91c2";
  // Six Versions, so that the two least used are `other`.
  const many = ["v0c11d2e3", "v1188aa00", "v40be7c11", "v5510ffd9", "v91c0de44", version];
  if (name === "sample") {
    return [
      traffic("organismsample-api-dev-omk2uz4mog", many, {
        perMinute: 220,
        triggers: [
          ["http", 0.9],
          ["cron", 0.02],
          ["queue", 0.08],
        ],
        errorShare: 0.03,
      }),
      traffic("organismsample-greeter-dev-x81vq0fz3c", many.slice(-2), {
        perMinute: 90,
        triggers: [["service", 1]],
        bucket: 68,
      }),
      traffic("organismsample-mailer-dev-p3rr66xq2k", many.slice(-1), {
        perMinute: 6,
        triggers: [
          ["queue", 0.8],
          ["cron", 0.2],
        ],
        bucket: 140,
        errorShare: 0.12,
      }),
      // Never shown.
      traffic("organism-router", [version], { perMinute: 220 }),
    ];
  }
  if (name === "console-a41f" || name === "scratch-e2b9") return [];
  const workers = (fixtureWorkers[name] ?? []).filter(({ role }) => role !== "router");
  return workers.map(({ script }) =>
    traffic(
      script,
      name === "docs-6b1f" ? ["v5a0e9b11", version] : [version],
      name === "shop-8f3a" ? { errorShare: 0.05 } : name === "jobs-2d9c" ? { errorShare: 0 } : {},
    ),
  );
};

// How each App's errors split by type. A name that is no error's reaches viewers
// as `other`.
const ERROR_SHARES: Record<string, readonly (readonly [string, number])[]> = {
  sample: [
    ["TypeError", 0.44],
    ["HTTP 5xx", 0.23],
    ["exceededCpu", 0.12],
    ["PaymentDeclinedError", 0.08],
    ["exceededMemory", 0.05],
    ["canceled", 0.04],
    ["RangeError", 0.02],
    ["Token 4242 Error", 0.02],
  ],
  "shop-8f3a": [["HTTP 5xx", 1]],
};
// Over 7 and 30 days the quieter Apps count a few errors too.
const SOME_ERRORS = [
  ["TypeError", 0.7],
  ["HTTP 5xx", 0.3],
] as const;

/**
 * The fixture's `GET /apps/{name}/metrics` body over `range`, ending at
 * `now`, or `undefined` for the App standing in for an organismd without the
 * route. Each App stands for one state:
 *
 * - `sample`: busy, several Workers, Versions, triggers and errors of many
 *   types, with messages that viewers must not see.
 * - `docs-6b1f`: a Roll, with two Instances.
 * - `console-a41f`: quiet, nothing counted.
 * - `shop-1c2d`: new, counted since an hour ago, by an organismd without error
 *   types.
 * - `docs-6b1f`, over 7 and 30 days: counted since three days ago.
 * - `sample`, over 7 and 30 days: a dozen Instances.
 * - `store-4b7e`, over 7 and 30 days: an organismd from before them.
 * - `blog-91be`: recording turned off eight hours ago, its CPU and memory still
 *   kept.
 * - `shop-8f3a`: batches and spans dropped, its errors all of one type.
 * - `jobs-2d9c`: no CPU or memory, as under `limits.mode none`, and no errors.
 * - `legacy-3310`: an organismd without the route.
 * - `metrics-55d0`: a read that fails, answering for another App.
 * - `chat-07aa`: an answer too long to read.
 */
export const fixtureMetrics = (name: string, range: MetricsRange, now: number) => {
  if (name === "legacy-3310") return undefined;
  if (name === "chat-07aa") return OVERSIZED;
  if (name === "store-4b7e" && range !== "24h") return NO_RANGE;
  const app = fixtureStatus.apps.find((candidate) => candidate.name === name);
  const stepSeconds = range === "24h" ? 60 : 3_600;
  const step = stepSeconds * 1_000;
  const length = { "24h": 24, "7d": 7 * 24, "30d": 30 * 24 }[range] * HOUR;
  const start = now - length;
  const age =
    name === "shop-1c2d" ? HOUR : name === "docs-6b1f" && range !== "24h" ? 3 * 24 * HOUR : length;
  // As organismd says it: figures are kept from here on, at a whole hour over
  // the longer ranges, and never from before the range.
  const since =
    range === "24h" ? now - age : Math.max(Math.floor((now - age) / step) * step, start);
  const times: number[] = [];
  for (let t = Math.ceil(since / step) * step; t < now; t += step) times.push(t);
  const series = fixtureTraffic(name).flatMap((spec) =>
    spec.versions.map((version, turn) => ({
      worker: spec.worker,
      version,
      points: times
        // Recording was turned off eight hours ago.
        .filter((t) => name !== "blog-91be" || t < now - 8 * HOUR)
        // Each Version serves its share of the range, the newest the last.
        .filter(
          (t) =>
            Math.min(
              Math.floor(((t - since) / (now - since)) * spec.versions.length),
              spec.versions.length - 1,
            ) === turn,
        )
        .map((t) => {
          const wave = 0.6 + 0.4 * Math.sin((t / HOUR) * (Math.PI / 12));
          const count = Math.round(
            spec.perMinute * (stepSeconds / 60) * wave * (0.6 + 0.8 * noise(name, spec.worker, t)),
          );
          const errors = Math.round(count * spec.errorShare * 2 * noise("errors", spec.worker, t));
          const failed = Math.min(errors, count);
          return {
            t,
            count,
            errors: failed,
            triggers: split(count, spec.triggers),
            statuses: split(count, [
              ["2xx", 1],
              ["4xx", 0.02],
              ["3xx", 0.04],
              ["5xx", count === 0 ? 0 : failed / count],
            ]),
            duration: {
              zero: 0,
              buckets: Object.entries(
                split(count, [
                  [String(spec.bucket), 1],
                  [String(spec.bucket - 6), 0.25],
                  [String(spec.bucket + 9), 0.08],
                  [String(spec.bucket + 26), 0.015],
                ]),
              ).map(([bucket, held]) => [Number(bucket), held]),
            },
          };
        })
        .filter((point) => point.count > 0),
    })),
  );
  const running =
    name === "jobs-2d9c"
      ? []
      : ((app?.instances ?? []) as ReturnType<typeof instance>[]).map((instance, index) => ({
          instance: instance.id,
          version: instance.version,
          ceilingMb: instance.memoryMb,
          // A Roll's replacement has only been running a little while.
          points: times
            .filter((t) => name !== "docs-6b1f" || index === 0 || t >= now - HOUR / 4)
            .map((t) => {
              const cpu = 2 + 30 * noise("cpu", instance.id, t);
              const memory = (140 + index * 35 + 20 * noise("memory", instance.id, t)) * MiB;
              return {
                t,
                cpu: { mean: cpu, max: cpu * 1.8 },
                memory: { mean: Math.round(memory), max: Math.round(memory * 1.1) },
              };
            }),
        }));
  // A month's Instances of one App: each gone when the next one started.
  const many = range !== "24h" && name === "sample";
  const instances = !many
    ? running
    : Array.from({ length: 12 }, (_, i) => {
        const [current] = running;
        const from = Math.floor((times.length * i) / 12);
        const points = current!.points.slice(from, Math.floor((times.length * (i + 1)) / 12));
        return { ...current!, instance: `sample.${i}`, points };
      });
  // The errors of the points the console draws: over a day, not those before
  // its first bin.
  const drawn =
    range === "24h"
      ? (Math.floor((now - 1) / BINS[range].step) - (BINS[range].bins - 1)) * BINS[range].step
      : 0;
  const failed = series
    .filter(({ worker }) => worker !== "organism-router")
    .flatMap(({ points }) => points)
    .reduce((sum, { t, errors }) => sum + (t >= drawn ? errors : 0), 0);
  const types = Object.entries(split(failed, ERROR_SHARES[name] ?? SOME_ERRORS)).map(
    ([type, count]) => ({
      type,
      count,
    }),
  );
  return {
    app: name === "metrics-55d0" ? "another" : name,
    range,
    stepSeconds,
    start,
    end: now,
    since,
    recording: name !== "blog-91be",
    histogram: { scale: 3, unit: "us" },
    dropped:
      name === "shop-8f3a" ? { batches: 17, exporter: true } : { batches: 0, exporter: false },
    series,
    instances,
    ...(name === "shop-1c2d"
      ? {}
      : {
          errors: {
            types,
            // As an admin's token would be answered; no viewer is.
            messages: types.map(({ type, count }) => ({
              type,
              message: "fixture-private-message",
              count,
            })),
          },
        }),
  };
};
