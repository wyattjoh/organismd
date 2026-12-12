import { describe, expect, test } from "bun:test";
import * as Redacted from "effect/Redacted";
import {
  type BindingRow,
  bindingConfig,
  consumerEntry,
  hostedClasses,
  pendingContainers,
  refusalOf,
  UNRESOLVED,
} from "../../src/bindings.ts";
import { encodeSettings } from "../../src/containers.ts";

// A bound Container's `hash.image`, as the Organism's provider gives it.
const boxSettings = encodeSettings({
  image: "docker.io/library/busybox:1.37",
  instance_type: "basic",
  max_instances: 3,
});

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

  test("translates Queue Consumers next to the producers", () => {
    const bound = [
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
    });
  });

  test("gives each container-backed class its container, SQLite-backed", () => {
    const bound: BindingRow[] = [
      {
        sid: "Box",
        data: {
          bindings: [{ type: "durable_object_namespace", name: "Box", className: "Box" }],
          containers: [{ className: "Box", dev: undefined, hash: boxSettings }],
        },
      },
    ];
    expect(refusal(bound)).toBeUndefined();
    expect(bindingConfig(bound, "shop")).toEqual({
      durable_objects: { bindings: [{ name: "Box", class_name: "Box" }] },
      containers: [
        {
          class_name: "Box",
          image: "docker.io/library/busybox:1.37",
          instance_type: "basic",
          max_instances: 3,
        },
      ],
      migrations: [{ tag: "class:Box", new_sqlite_classes: ["Box"] }],
    });
  });

  test("waits for a Container whose settings aren't known yet", () => {
    const bound: BindingRow[] = [
      {
        sid: "Box",
        data: {
          bindings: [{ type: "durable_object_namespace", name: "Box", className: "Box" }],
          containers: [{ className: "Box", dev: undefined, hash: undefined }],
        },
      },
    ];
    expect(refusal(bound)).toBeUndefined();
    expect(pendingContainers(bound)).toEqual(["Box"]);
    expect(pendingContainers(rows)).toEqual([]);
  });

  test("translates service bindings, with or without an entrypoint", () => {
    const bound = [
      row("Greeter", { type: "service", name: "Greeter", service: "greeter" }),
      row("Named", {
        type: "service",
        name: "Named",
        service: "greeter",
        entrypoint: "Named",
        props: { tenant: "a", flags: [true, false] },
      }),
    ];
    expect(refusal(bound)).toBeUndefined();
    expect(bindingConfig(bound, "shop")).toEqual({
      services: [
        { binding: "Greeter", service: "greeter" },
        {
          binding: "Named",
          service: "greeter",
          entrypoint: "Named",
          props: { tenant: "a", flags: [true, false] },
        },
      ],
    });
  });

  test("checks resolved service props without exposing secrets", () => {
    const propsBinding = (value: unknown) =>
      row("Api", { type: "service", name: "Api", service: "api", props: { nested: [value] } });
    expect(refusal([propsBinding(UNRESOLVED)])).toBeUndefined();
    const message = refusal([propsBinding(Redacted.make("test-only-secret"))]);
    expect(message).toContain("JSON object without secrets");
    expect(message).not.toContain("test-only-secret");
  });

  test("translates a Dynamic Worker loader into its binding name alone", () => {
    const bound = [row("Loader", { type: "worker_loader", name: "LOADER" })];
    expect(refusal(bound)).toBeUndefined();
    expect(bindingConfig(bound, "shop")).toEqual({ worker_loaders: [{ binding: "LOADER" }] });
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
      "different props on one service binding",
      [
        row("Api", { type: "service", name: "Api", service: "api", props: { tenant: "a" } }),
        row("Api", { type: "service", name: "Api", service: "api", props: { tenant: "b" } }),
      ],
      "binding name Api is bound twice",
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
      "Durable Object binding Counter reaches class Counter on another Worker (other), which an Organism does not support; expose RPC methods on other that use it and call them through `bindWorker`",
    ],
    [
      "a container on a class the Worker doesn't host",
      [{ sid: "Box", data: { containers: [{ className: "Box", hash: boxSettings }] } }],
      "Container class Box is not a Durable Object class this Worker hosts",
    ],
    [
      "a container without the Organism provider's settings",
      [
        row("Box", { type: "durable_object_namespace", name: "Box", className: "Box" }),
        { sid: "Box", data: { containers: [{ className: "Box", hash: "sha256:abc" }] } },
      ],
      "Container class Box's Container has no settings from the Organism provider",
    ],
    [
      "two Containers with different settings for one class",
      [
        row("Box", { type: "durable_object_namespace", name: "Box", className: "Box" }),
        { sid: "One", data: { containers: [{ className: "Box", hash: boxSettings }] } },
        {
          sid: "Two",
          data: {
            containers: [
              {
                className: "Box",
                hash: encodeSettings({
                  image: "docker.io/library/busybox:1.36",
                  instance_type: "basic",
                  max_instances: 3,
                }),
              },
            ],
          },
        },
      ],
      'Container class Box is declared by two Containers with different settings ("One" and "Two")',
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

  const hosted = (name: string, className: string, more: Record<string, unknown> = {}) =>
    row(name, { type: "durable_object_namespace", name, className, ...more });

  test("allows retiring a Durable Object class, leaving it out of celld's config", () => {
    const tally = [hosted("Tally", "Tally")];
    expect(refusal(tally, ["Counter"])).toBeUndefined();
    expect(refusal([], ["Counter"])).toBeUndefined();
    expect(bindingConfig(tally, "shop")).toEqual({
      durable_objects: { bindings: [{ name: "Tally", class_name: "Tally" }] },
      migrations: [{ tag: "class:Tally", new_sqlite_classes: ["Tally"] }],
    });
  });

  test("refuses renaming a Durable Object class", () => {
    const message =
      "Durable Object class Counter would be renamed to Tally, which an Organism does not support";
    // `renamedFrom` names the class the Worker hosted before.
    expect(refusal([hosted("Tally", "Tally", { renamedFrom: "Counter" })], ["Counter"])).toContain(
      message,
    );
    // A new `className` under the binding that held the class before.
    expect(refusal([hosted("Counter", "Tally")], ["Counter"])).toContain(message);
    expect(
      refusalOf([hosted("Store", "Tally")], {
        script: "shop",
        previousClasses: ["Counter"],
        previousBindings: { Store: "Counter" },
      }),
    ).toContain(message);
  });

  test("leaves out Domain's retiring classes the Worker doesn't host, and refuses one it does", () => {
    const retiring: BindingRow = {
      sid: "Shop.Domain",
      data: {
        retiringClasses: [
          { group: "Shop", className: "Shop.Counter", binding: "Shop.Counter" },
          { group: "Shop", className: "Domain", binding: "Shop.Counter.BeforeVersions" },
        ],
      },
    };
    expect(refusal([retiring])).toBeUndefined();
    expect(refusal([retiring], ["Shop.Counter"])).toBe(
      'Durable Object class Shop.Counter retires by moving its objects into another class (from "Shop.Domain"), which an Organism can\'t run yet',
    );
  });

  test("refuses renaming a class an earlier deploy retired", () => {
    expect(
      refusalOf([hosted("Tally", "Tally", { renamedFrom: "Counter" })], {
        script: "shop",
        previousClasses: [],
        retiredClasses: ["Counter"],
      }),
    ).toContain("Durable Object class Counter would be renamed to Tally");
  });

  test("hosts a retired class again under a binding that held another class", () => {
    expect(
      refusalOf([hosted("Store", "Counter")], {
        script: "shop",
        previousClasses: ["Tally"],
        previousBindings: { Store: "Tally" },
        retiredClasses: ["Counter"],
      }),
    ).toBeUndefined();
  });

  test("leaves an inert `renamedFrom` alone", () => {
    // The Worker never hosted the old class, or still does.
    expect(refusal([hosted("Tally", "Tally", { renamedFrom: "Counter" })])).toBeUndefined();
    expect(
      refusal(
        [hosted("Tally", "Tally", { renamedFrom: "Counter" }), hosted("Counter", "Counter")],
        ["Counter"],
      ),
    ).toBeUndefined();
  });

  test("still refuses transferring a Durable Object class", () => {
    expect(refusal([hosted("Tally", "Tally", { transferredFrom: ["Other"] })])).toContain(
      "Durable Object class Tally is transferred from another Worker",
    );
  });

  test("allows env values, which the Entry wrapper delivers", () => {
    expect(
      refusal([
        { sid: "Extra", data: { env: { GREETING: "hi" } } },
        row("Key", { type: "secret_text", name: "Key", text: "s" }),
        row("Flags", { type: "json", name: "Flags", json: { on: true } }),
        row("Plain", { type: "plain_text", name: "Plain", text: "p" }),
      ]),
    ).toBeUndefined();
  });

  test("deploys a dotted Durable Object class bound under its own name", () => {
    const view = [
      row("View", {
        type: "durable_object_namespace",
        name: "Model.View",
        className: "Model.View",
      }),
    ];
    expect(refusal(view)).toBeUndefined();
    expect(bindingConfig(view, "shop")).toEqual({
      durable_objects: { bindings: [{ name: "Model.View", class_name: "Model.View" }] },
      migrations: [{ tag: "class:Model.View", new_sqlite_classes: ["Model.View"] }],
    });
  });

  test("refuses an empty or reserved Durable Object binding name", () => {
    for (const name of ["", "__ORGANISM_Box"]) {
      expect(
        refusal([row("Box", { type: "durable_object_namespace", name, className: "Box" })]),
      ).toContain(`binding name ${JSON.stringify(name)}`);
    }
  });

  test("allows binding names that aren't short JavaScript identifiers", () => {
    for (const name of ["Model.View", "1st", "x".repeat(129)]) {
      const bound = [row("Cache", { type: "kv_namespace", name, namespaceId: "cache" })];
      expect(refusal(bound)).toBeUndefined();
      expect(bindingConfig(bound, "shop")).toEqual({
        kv_namespaces: [{ binding: name, id: "cache" }],
      });
    }
  });

  test.each([
    "ai",
    "vectorize",
    "hyperdrive",
    "analytics_engine",
    "browser",
    "images",
    "send_email",
    "pipelines",
    "ratelimit",
    "secrets_store_secret",
    "dispatch_namespace",
    "mtls_certificate",
  ])("refuses the unsupported binding type %s", (type) => {
    expect(refusal([row("Unsupported", { type, name: "BINDING" })])).toContain(
      `binding BINDING has type \`${type}\``,
    );
  });

  test("allows a new Durable Object class next to the existing ones", () => {
    expect(refusal(rows, ["Counter"])).toBeUndefined();
  });
});
