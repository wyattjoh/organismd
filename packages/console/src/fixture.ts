// A hand-written `GET /status` response covering the states the
// console must render. It keeps the private fields (`env`, `owner`,
// `managedBy`) the real daemon returns, so the Worker's redaction is exercised.
import type { CommittedWorkers } from "./config.ts";
import type { CellHydration, WorkerRole } from "./status.ts";
import type { LogLine } from "./messages.ts";

const MiB = 1024 * 1024;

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
          rssBytes: (180 + index * 41) * MiB,
          inUseBytes: (150 + index * 35) * MiB,
          cpuPercent: 2.4 + index * 1.3,
          pressured: false,
          memoryHeadroom: true,
          shedding: null,
          restoring: 0,
          activating: 0,
          capacityWaiting: 0,
          version: "v7f3a91c2",
          error: null,
          hydration: [],
          ...celld,
        },
      }),
  ...overrides,
});

/**
 * A paged cell of `blog-91be`'s, restored `agoMs` before the fixture
 * loads.
 */
const pagedCell = (
  cell: string,
  agoMs: number,
  overrides: Partial<CellHydration>,
): CellHydration => ({
  cell,
  status: "hydrating",
  startedAt: Date.now() - agoMs,
  restoreObjects: 1785,
  restoreBytes: 7.9 * 1024 * MiB,
  rateMbps: 4,
  completed: null,
  loadedRatio: 0.21,
  ...overrides,
});

/**
 * Each `blog-91be` Node's paged cells, one of every hydration status, the
 * disabled and stopped ones warning and the closed one not.
 */
const blogHydration = [
  [
    pagedCell("do:blog-91be/Posts/4e1a", 6 * 60_000, {}),
    pagedCell("do:blog-91be/Comments/9c07", 40 * 60_000, {
      status: "complete",
      restoreObjects: 212,
      restoreBytes: 640 * MiB,
      completed: { pages: 344_471, faults: 1_204, steps: 1_346, elapsedMs: 1_110_000 },
      loadedRatio: 1,
    }),
  ],
  [
    pagedCell("do:blog-91be/Posts/4e1a", 3 * 3_600_000, {
      status: "disabled",
      rateMbps: 0,
      loadedRatio: 0.08,
    }),
  ],
  [
    pagedCell("do:blog-91be/Posts/4e1a", 12 * 60_000, { status: "stopped", loadedRatio: null }),
    pagedCell("do:blog-91be/Media/22b8", 111 * 60_000, { status: "closed", loadedRatio: null }),
  ],
];

const SECRETS = "__ORGANISM_SECRET_NAMES";

type RawWorker = {
  role: WorkerRole;
  script: string;
  artifact: string;
  config: Record<string, unknown>;
};

/**
 * Each single-Worker App's raw Artifact `config`, in celld's `wrangler.json`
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

const ROUTES = "__ORGANISM_ROUTES";

/**
 * Every committed App's Workers in deploy order, as organismd's
 * `GET /apps/{name}/workers` lists them: each single-Worker App as its
 * anchor, plus a routed multi-Worker App (its members, the anchor, then
 * `organism-router`) and one committed without a router.
 */
const fixtureWorkers: Record<string, RawWorker[]> = {
  ...Object.fromEntries(
    Object.entries(singleWorkerConfigs).map(([name, { artifact, config }]) => [
      name,
      [{ role: "anchor", script: name, artifact, config }],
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
      role: "anchor",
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
      role: "anchor",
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
        // The anchor, and a Worker no Commit deploys.
        services: [
          { binding: "JOBS", service: "jobs-2d9c" },
          { binding: "NOTIFY", service: "jobs-notifier" },
        ],
        vars: { [SECRETS]: '["RUNNER_TOKEN"]' },
      },
    },
    {
      role: "anchor",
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

const app = (name: string, overrides: Record<string, unknown>) => ({
  name,
  owner: `{"stack":"${name}","stage":"prod"}`,
  managedBy: { stack: name, stage: "prod" },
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
  })),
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
      version: "v0d1e2f3a",
      nodes: [node("console-a41f", 0, {}, { version: "v0d1e2f3a", ownedCells: 0 })],
    }),
    app("blog-91be", {
      memoryMb: 1024,
      version: "v5c88b014",
      nodes: [0, 1, 2].map((i) =>
        node("blog-91be", i, {}, { version: "v5c88b014", hydration: blogHydration[i] }),
      ),
    }),
    app("shop-1c2d", {
      version: "v3e0b7d55",
      nodes: [0, 1].map((i) => node("shop-1c2d", i, {}, { version: "v3e0b7d55" })),
    }),
    app("shop-8f3a", {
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
      placementWeight: 2,
      converged: false,
      nodes: [
        node(
          "chat-07aa",
          0,
          { restarts: 1, memoryMb: 1_365 },
          {
            ownedCells: 902,
            rssBytes: 1_410 * MiB,
            inUseBytes: 1_380 * MiB,
            cpuPercent: 186.4,
            pressured: true,
            memoryHeadroom: false,
            shedding: "memory",
            restoring: 14,
            activating: 4,
            capacityWaiting: 23,
          },
        ),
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
      nodes: [
        node(
          "metrics-55d0",
          0,
          { healthy: false },
          {
            ownedCells: null,
            rssBytes: null,
            inUseBytes: null,
            cpuPercent: null,
            pressured: null,
            memoryHeadroom: null,
            shedding: null,
            restoring: null,
            activating: null,
            capacityWaiting: null,
            version: null,
            error: "GET /state: timed out after 2s",
          },
        ),
      ],
      converged: false,
    }),
    app("store-4b7e", {
      version: "v2d4f6a8c",
      nodes: [0, 1].map((i) => node("store-4b7e", i, {}, { version: "v2d4f6a8c" })),
    }),
    app("jobs-2d9c", {
      version: "v8e6c4a20",
      nodes: [node("jobs-2d9c", 0, {}, { version: "v8e6c4a20" })],
    }),
    app("sample", {
      version: "v2d289ca3",
      nodes: [node("sample", 0, {}, { version: "v2d289ca3" })],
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
  { level: "info", message: "celld::fleet: cell lease renewed" },
  { level: "warn", message: "celld::actor: ownership renewal slow" },
];

/**
 * The `n`th sample log line of App `name`'s first Node, printed at `ts`,
 * as `GET /apps/{name}/logs` streams one: its Workers (all but the router,
 * which tags nothing) and its Node take turns.
 */
export const fixtureLogLine = (name: string, n: number, ts: number): LogLine => {
  const scripts = (fixtureWorkers[name] ?? [])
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
