import { describe, expect, test } from "bun:test";
import {
  type BindingRow,
  bindingConfig,
  consumerEntry,
  hostedClasses,
  refusalOf,
  varsConfig,
} from "../../src/bindings.ts";

const row = (sid: string, ...bindings: Record<string, unknown>[]): BindingRow => ({
  sid,
  data: { bindings },
});

const rows: BindingRow[] = [
  row("Cache", { type: "kv_namespace", name: "Cache", namespaceId: "cache" }),
  row("Db", { type: "d1", name: "Db", databaseId: "shop-db" }),
  row("Files", { type: "r2_bucket", name: "Files", bucketName: "files", jurisdiction: undefined }),
  row("Jobs", {
    type: "queue",
    name: "Jobs",
    queueName: "jobs",
    queueId: "jobs",
  }),
  row("Counter", {
    type: "durable_object_namespace",
    name: "Counter",
    className: "Counter",
    scriptName: undefined,
  }),
  // Stock layers bind the same resource from more than one place.
  row("Cache", { type: "kv_namespace", name: "Cache", namespaceId: "cache" }),
];

const refusal = (bound: BindingRow[], previousClasses: string[] = []) =>
  refusalOf(bound, { script: "shop", previousClasses });

describe("bindingConfig", () => {
  test("translates each binding into celld's shape", () => {
    expect(refusal(rows)).toBeUndefined();
    expect(bindingConfig(rows, "shop")).toEqual({
      kv_namespaces: [{ binding: "Cache", id: "cache" }],
      d1_databases: [{ binding: "Db", database_name: "shop-db" }],
      r2_buckets: [{ binding: "Files", bucket_name: "files" }],
      queues: { producers: [{ binding: "Jobs", queue: "jobs" }] },
      durable_objects: { bindings: [{ name: "Counter", class_name: "Counter" }] },
      migrations: [{ tag: "class:Counter", new_sqlite_classes: ["Counter"] }],
    });
  });

  test("translates service bindings and Queue Consumers", () => {
    const bound = [
      row("Helper", { type: "service", name: "Helper", service: "helper" }),
      row("Admin", { type: "service", name: "Admin", service: "admin", entrypoint: "Admin" }),
      row("Jobs", { type: "queue", name: "Jobs", queueName: "jobs", queueId: "jobs" }),
    ];
    expect(refusal(bound)).toBeUndefined();
    const consumers = [
      consumerEntry({ queueId: "later", scriptName: "shop" }),
      consumerEntry({
        queueId: "jobs",
        scriptName: "shop",
        deadLetterQueue: "dead",
        settings: { batchSize: 5, maxWaitTimeMs: 1500, maxRetries: 2 },
      }),
    ];
    expect(bindingConfig(bound, "shop", consumers)).toEqual({
      queues: {
        producers: [{ binding: "Jobs", queue: "jobs" }],
        consumers: [
          {
            queue: "jobs",
            max_batch_size: 5,
            max_batch_timeout: 2,
            max_retries: 2,
            dead_letter_queue: "dead",
          },
          { queue: "later" },
        ],
      },
      services: [
        { binding: "Admin", service: "admin", entrypoint: "Admin" },
        { binding: "Helper", service: "helper" },
      ],
    });
  });

  test("deploys string env values as vars", () => {
    expect(varsConfig({ JOBS: "jobs" })).toEqual({ vars: { JOBS: "jobs" } });
    expect(varsConfig({})).toEqual({});
    expect(varsConfig(undefined)).toEqual({});
  });

  test("is empty for a Worker without bindings", () => {
    expect(bindingConfig([], "shop")).toEqual({});
    expect(bindingConfig([{ sid: "Cron", data: { crons: ["* * * * *"] } }], "shop")).toEqual({});
  });

  test("hosts a class bound through the Worker's own script name", () => {
    const own = row("Counter", {
      type: "durable_object_namespace",
      name: "Counter",
      className: "Counter",
      scriptName: "shop",
    });
    expect(hostedClasses([own], "shop")).toEqual(["Counter"]);
  });
});

describe("refusalOf", () => {
  const cases: [string, BindingRow[], string][] = [
    [
      "an unsupported binding type",
      [row("Ai", { type: "ai", name: "Ai" })],
      "binding Ai has type `ai`",
    ],
    [
      "service props",
      [row("Api", { type: "service", name: "Api", service: "api", props: { tenant: "a" } })],
      "service binding Api sets `props`",
    ],
    [
      "an R2 jurisdiction",
      [row("Files", { type: "r2_bucket", name: "Files", bucketName: "f", jurisdiction: "eu" })],
      'R2 binding Files sets jurisdiction "eu"',
    ],
    [
      "a Durable Object transfer",
      [
        row("Counter", {
          type: "durable_object_namespace",
          name: "Counter",
          className: "Counter",
          transferredFrom: "OldApi",
        }),
      ],
      "Durable Object class Counter is transferred from another Worker",
    ],
    [
      "a Durable Object on another Worker",
      [
        row("Counter", {
          type: "durable_object_namespace",
          name: "Counter",
          className: "Counter",
          scriptName: "other",
        }),
      ],
      "Durable Object binding Counter reaches class Counter on another Worker (other)",
    ],
    [
      "a container",
      [{ sid: "Box", data: { containers: [{ className: "Box" }] } }],
      "Durable Object class Box runs a container",
    ],
    [
      "env contributed through a binding",
      [{ sid: "Extra", data: { env: { GREETING: "hi" } } }],
      'env contributed through a binding is not supported yet (from "Extra")',
    ],
    [
      "one name bound to two resources",
      [
        row("Cache", { type: "kv_namespace", name: "Cache", namespaceId: "a" }),
        row("Cache", { type: "kv_namespace", name: "Cache", namespaceId: "b" }),
      ],
      "binding name Cache is bound twice",
    ],
  ];
  for (const [what, bound, message] of cases) {
    test(`refuses ${what}`, () => {
      expect(refusal(bound)).toContain(message);
    });
  }

  test("refuses deleting or renaming a Durable Object class", () => {
    const renamed = row("Tally", {
      type: "durable_object_namespace",
      name: "Tally",
      className: "Tally",
    });
    expect(refusal([renamed], ["Counter"])).toContain(
      "Durable Object class Counter would be deleted or renamed",
    );
    expect(refusal([], ["Counter"])).toContain("Durable Object class Counter");
  });

  test("allows a new Durable Object class next to the existing ones", () => {
    expect(refusal(rows, ["Counter"])).toBeUndefined();
  });
});
