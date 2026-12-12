import { describe, expect, test } from "bun:test";
import * as Effect from "effect/Effect";
import * as Redacted from "effect/Redacted";
import {
  type BindingRow,
  bindingConfig,
  consumerEntry,
  hostedClasses,
  refusalOf,
  UNRESOLVED,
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
    const pending = [propsBinding(UNRESOLVED)];
    expect(refusal(pending)).toBeUndefined();
    expect(
      refusalOf(pending, {
        script: "shop",
        previousClasses: [],
        requireResolvedServiceProps: true,
      }),
    ).toContain("JSON object without secrets");
    const canary = "test-only-secret";
    for (const marker of [
      Redacted.make(canary),
      { __redacted__: canary },
      { _tag: "Redacted", value: canary },
      Effect.succeed({ __redacted__: canary }),
      Object.defineProperty({}, "toJSON", { value: () => ({ __redacted__: canary }) }),
    ]) {
      for (const value of [marker, { pending: UNRESOLVED, known: [marker] }]) {
        const message = refusal([propsBinding(value)]);
        expect(message?.includes("JSON object without secrets")).toBe(true);
        expect(message?.includes(canary)).toBe(false);
      }
    }
  });

  test("compares duplicate service props structurally and only once both are resolved", () => {
    const service = (props: unknown) =>
      row("Api", { type: "service", name: "Api", service: "api", props });
    const first = service({ outer: [{ a: 1, b: 2 }, true] });
    const reordered = service({ outer: [{ b: 2, a: 1 }, true] });
    const pending = service({ outer: [{ a: UNRESOLVED, b: 2 }, true] });
    const conflict = service({ outer: [true, { a: 1, b: 2 }] });
    expect(refusal([first, reordered])).toBeUndefined();
    expect(bindingConfig([first, reordered], "shop").services).toHaveLength(1);
    expect(refusal([pending, first])).toBeUndefined();
    expect(refusal([first, pending])).toBeUndefined();
    expect(refusal([first, pending, conflict])).toContain("bound twice");
    expect(refusal([first, conflict])).toContain("bound twice");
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
      "a Container binding",
      [{ sid: "Box", data: { containers: [{ className: "Box", hash: UNRESOLVED }] } }],
      "Containers are not supported",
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
