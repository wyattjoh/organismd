import { describe, expect, test } from "bun:test";
import { BunServices } from "@effect/platform-bun";
import * as Output from "alchemy/Output";
import { Stack } from "alchemy/Stack";
import { inMemoryState } from "alchemy/State";
import * as Effect from "effect/Effect";
import * as Exit from "effect/Exit";
import * as Redacted from "effect/Redacted";
import { appWorkersOf, componentOf, isRoutedWorker, refuseUnsupported } from "../../src/checks.ts";

type Declared = { Type: string; id: string; Props: Record<string, unknown> };

const resource = ({ Type, id, Props }: Declared) => ({ Type, FQN: id, LogicalId: id, Props });

// A value that waits on another resource's output, like `cache.namespaceId`
// for a KV namespace the plan creates.
const cache = resource({ Type: "Cloudflare.KV.Namespace", id: "Cache", Props: {} });
const pending = new Output.PropExpr(Output.of(cache as any), "namespaceId");

/**
 * The sweep's refusal for a stack of `declared` resources, or `undefined`.
 */
const sweep = async (
  declared: Declared[],
  bindings: Record<string, unknown[]> = {},
  recorded: Record<string, unknown> = {},
) => {
  const resources = Object.fromEntries([cache, ...declared.map(resource)].map((r) => [r.FQN, r]));
  const exit = await Effect.runPromiseExit(
    refuseUnsupported().pipe(
      Effect.provide(BunServices.layer),
      Effect.provide(inMemoryState({ Test: { unit: recorded as any } })),
      Effect.provideService(Stack, {
        name: "Test",
        stage: "unit",
        resources,
        bindings,
        actions: {},
        output: undefined,
      } as any),
    ),
  );
  return Exit.isSuccess(exit) ? undefined : String(Exit.isFailure(exit) && exit.cause);
};

const bucket = (Props: Record<string, unknown>): Declared => ({
  Type: "Cloudflare.R2.Bucket",
  id: "Files",
  Props,
});

const worker = (Props: Record<string, unknown>): Declared => ({
  Type: "Cloudflare.Worker",
  id: "Api",
  Props: { main: "./worker.ts", ...Props },
});

describe("refuseUnsupported", () => {
  test("allows expression-backed props that resolve to allowed values", async () => {
    expect(
      await sweep([
        worker({ routes: Output.literal([]), env: Output.literal({}), tags: [pending] }),
        bucket({
          name: pending,
          jurisdiction: Output.literal("default"),
          cors: Output.literal([]).pipe(Output.map((rules) => rules)),
        }),
      ]),
    ).toBeUndefined();
  });

  for (const [what, jurisdiction] of [
    ["a literal", Output.literal("eu")],
    [
      "an expression over a literal",
      Output.literal("EU").pipe(Output.map((j: string) => j.toLowerCase())),
    ],
    ["a raw Effect, which reaches the provider unevaluated", Effect.succeed("eu")],
  ] as const) {
    test(`refuses a jurisdiction from ${what} next to an unresolved name`, async () => {
      expect(await sweep([bucket({ name: pending, jurisdiction })])).toContain(
        "R2 bucket Files: jurisdiction",
      );
    });
  }

  test("refuses expression-backed unsupported Worker props", async () => {
    expect(await sweep([worker({ routes: Output.literal([{ pattern: "a/*" }]) })])).toContain(
      "Worker Api: `routes` is not supported",
    );
  });

  test("allows assets and refuses routing celld doesn't take", async () => {
    expect(
      await sweep([
        worker({
          assets: {
            directory: "./public",
            notFoundHandling: "404-page",
            runWorkerFirst: ["/api/*", "!/api/docs"],
          },
        }),
        worker({ assets: pending }),
      ]),
    ).toBeUndefined();
    expect(
      await sweep([worker({ assets: { directory: "./public", serveDirectly: false } })]),
    ).toContain("Worker Api: `assets.serveDirectly` is not supported");
    for (const routes of [["api/*"], ["/a", "/a"], ["!/a"], []]) {
      expect(
        await sweep([worker({ assets: { directory: "./public", runWorkerFirst: routes } })]),
      ).toContain("Worker Api: `assets.runWorkerFirst`");
    }
  });

  test("allows env values of every kind and refuses organism's reserved names", async () => {
    expect(
      await sweep([
        worker({
          env: {
            GREETING: "hi",
            JOBS: pending,
            NAME: Output.literal("x"),
            TOKEN: Redacted.make("s"),
            LIMITS: Output.literal({ max: 1 }),
          },
        }),
      ]),
    ).toBeUndefined();
    expect(await sweep([worker({ env: { __ORGANISM_X: Output.literal("x") } })])).toContain(
      "Worker Api: env name __ORGANISM_X starts with __ORGANISM_",
    );
  });
});

describe("refuseUnsupported for service bindings and Queue Consumers", () => {
  const api = resource({ Type: "Cloudflare.Worker", id: "Api", Props: { main: "./api.ts" } });
  const helperOf = (Props: Record<string, unknown>): Declared => ({
    Type: "Cloudflare.Worker",
    id: "Helper",
    Props: { main: "./helper.ts", ...Props },
  });
  const helper = resource(helperOf({}));
  const jobs = resource({ Type: "Cloudflare.Queues.Queue", id: "Jobs", Props: {} });
  const nameOf = (worker: object) => new Output.PropExpr(Output.of(worker as any), "workerName");
  // An App as `Organism.App` declares it, with the Co-hosted Workers it
  // found then.
  const app = (id: string, worker: object, cohosted: object[] = []): Declared => ({
    Type: "Organism.App",
    id,
    Props: { worker, cohosted },
  });
  const bindsTo = (worker: object, name = (worker as { FQN: string }).FQN) => ({
    sid: name,
    data: { bindings: [{ type: "service", name, service: nameOf(worker) }] },
  });
  const workerOf = (id: string, Props: Record<string, unknown> = {}): Declared => ({
    Type: "Cloudflare.Worker",
    id,
    Props: { main: `./${id}.ts`, ...Props },
  });
  const consumer = (id: string, Props: Record<string, unknown>): Declared => ({
    Type: "Cloudflare.Queues.Consumer",
    id,
    Props: { queueId: new Output.PropExpr(Output.of(jobs as any), "queueId"), ...Props },
  });

  test("allows a service binding to another Worker of the stack", async () => {
    expect(
      await sweep([worker({}), helperOf({}), app("Shop", api, [helper])], {
        Api: [bindsTo(helper)],
      }),
    ).toBeUndefined();
    // A literal naming a Worker whose `name` pins it reaches it too.
    expect(
      await sweep([worker({}), helperOf({ name: "helper" }), app("Shop", api, [helper])], {
        Api: [
          {
            sid: "Helper",
            data: { bindings: [{ type: "service", name: "Helper", service: "helper" }] },
          },
        ],
      }),
    ).toBeUndefined();
  });

  test("refuses a service binding to a Worker outside the stack, naming it", async () => {
    expect(
      await sweep([worker({}), app("Shop", api)], {
        Api: [
          {
            sid: "Other",
            data: { bindings: [{ type: "service", name: "Other", service: "elsewhere" }] },
          },
        ],
      }),
    ).toContain(
      'Worker Api: service binding Other reaches "elsewhere", which is no Worker in this stack',
    );
  });

  test("orders an App's Workers callees before callers, cutting a cycle", () => {
    const [b, c] = [resource(workerOf("B")), resource(workerOf("C"))];
    const stack = {
      resources: Object.fromEntries([api, b, c].map((r) => [r.FQN, r])),
      bindings: {
        Api: [bindsTo(b), bindsTo(c)],
        B: [bindsTo(c)],
        C: [bindsTo(api)],
      },
    };
    expect(appWorkersOf(stack, "Api")).toEqual(["C", "B", "Api"]);
  });

  describe("componentOf", () => {
    const declare = (workers: Declared[], bindings: Record<string, unknown[]> = {}) => ({
      resources: Object.fromEntries(workers.map(resource).map((r) => [r.FQN, r])),
      bindings,
    });
    const [b, c, d] = [resource(workerOf("B")), resource(workerOf("C")), resource(workerOf("D"))];

    test("makes a Worker binding no other, and bound by none, a component of one", () => {
      expect(componentOf(declare([workerOf("Api")]), "Api")).toEqual({
        workers: ["Api"],
        roots: ["Api"],
        anchor: "Api",
        committers: ["Api"],
      });
    });

    test("joins a caller and its callees, anchored and Committed by the single root", () => {
      const stack = declare([workerOf("Api"), workerOf("B"), workerOf("C")], {
        Api: [bindsTo(b)],
        B: [bindsTo(c)],
      });
      const expected = {
        workers: ["C", "B", "Api"],
        roots: ["Api"],
        anchor: "Api",
        committers: ["Api"],
      };
      // Every member finds the same component.
      expect(componentOf(stack, "Api")).toEqual(expected);
      expect(componentOf(stack, "C")).toEqual(expected);
    });

    test("anchors two roots sharing a callee on the first by logical ID, both Committing", () => {
      const stack = declare([workerOf("D"), workerOf("Api"), workerOf("C")], {
        D: [bindsTo(c)],
        Api: [bindsTo(c)],
      });
      expect(componentOf(stack, "C")).toEqual({
        workers: ["C", "Api", "D"],
        roots: ["Api", "D"],
        anchor: "Api",
        committers: ["Api", "D"],
      });
    });

    test("has no committer when a cycle hangs off the roots' reach", () => {
      // Api binds C; D and B bind each other, and D binds C: no root reaches
      // D or B.
      const stack = declare([workerOf("Api"), workerOf("B"), workerOf("C"), workerOf("D")], {
        Api: [bindsTo(c)],
        B: [bindsTo(d)],
        D: [bindsTo(b), bindsTo(c)],
      });
      expect(componentOf(stack, "C")).toMatchObject({ roots: ["Api"], committers: [] });
    });

    test("has no anchor for a cycle with no root", () => {
      const stack = declare([workerOf("C"), workerOf("D")], { C: [bindsTo(d)], D: [bindsTo(c)] });
      expect(componentOf(stack, "C")).toMatchObject({
        roots: [],
        anchor: undefined,
        committers: [],
      });
    });

    test("leaves a component that an App's Worker belongs to to the App", () => {
      const stack = declare(
        [workerOf("Api"), workerOf("B"), workerOf("C"), app("Shop", api, [b])],
        {
          Api: [bindsTo(b)],
          C: [bindsTo(b)],
        },
      );
      expect(componentOf(stack, "C")).toBeUndefined();
      expect(componentOf(stack, "Api")).toBeUndefined();
    });
  });

  describe("for Workers joined by service bindings", () => {
    test("routes a component of more than one Worker", () => {
      const admin = resource(workerOf("Admin"));
      const stack = {
        resources: Object.fromEntries([api, helper, admin].map((r) => [r.FQN, r])),
        bindings: { Api: [bindsTo(helper)] },
      };
      expect(isRoutedWorker(stack, "Api")).toBe(true);
      expect(isRoutedWorker(stack, "Helper")).toBe(true);
      expect(isRoutedWorker(stack, "Admin")).toBe(false);
    });

    test("refuses two Workers of one component hosting one Durable Object class", async () => {
      expect(
        await sweep([worker({}), helperOf({})], {
          Api: [counter(), bindsTo(helper)],
          Helper: [counter(nameOf(helper))],
        }),
      ).toContain(
        "App of Worker Api: Workers Helper and Api both host Durable Object class Counter",
      );
      // Two components each keep their own.
      expect(
        await sweep([worker({}), helperOf({})], { Api: [counter()], Helper: [counter()] }),
      ).toBeUndefined();
    });

    test("refuses two Workers of one component setting an App-wide setting differently", async () => {
      expect(
        await sweep(
          [worker({ organism: { memoryMb: 512 } }), helperOf({ organism: { memoryMb: 256 } })],
          {
            Api: [bindsTo(helper)],
          },
        ),
      ).toContain(
        "App of Worker Api: Workers Helper and Api set `organism.memoryMb` to 256 and 512, but the Workers of one App share its Node",
      );
      // One member's setting is the App's, and two separate Apps each keep
      // their own.
      expect(
        await sweep([worker({}), helperOf({ organism: { memoryMb: 256 } })], {
          Api: [bindsTo(helper)],
        }),
      ).toBeUndefined();
      expect(
        await sweep([
          worker({ organism: { memoryMb: 512 } }),
          helperOf({ organism: { memoryMb: 256 } }),
        ]),
      ).toBeUndefined();
      // A value waiting on another resource is checked once it is known.
      expect(
        await sweep(
          [worker({ organism: { memoryMb: 512 } }), helperOf({ organism: { memoryMb: pending } })],
          {
            Api: [bindsTo(helper)],
          },
        ),
      ).toBeUndefined();
    });

    test("refuses an `organism` key it doesn't know or tags it can't apply", async () => {
      expect(await sweep([worker({ organism: { memoryMB: 512 } })])).toContain(
        "Worker Api: `organism.memoryMB` is not a setting; use memoryMb, placementWeight, nodeEnv or tailscale",
      );
      expect(await sweep([worker({ organism: { tailscale: { tags: ["web"] } } })])).toContain(
        'Worker Api: `organism.tailscale.tags`: "web" is not a tag; use the form tag:name',
      );
      expect(
        await sweep([
          worker({ workersDev: false, organism: { tailscale: { tags: ["tag:web"] } } }),
        ]),
      ).toContain(
        "Worker Api: `organism.tailscale.tags` tags the Worker's own Tailscale Service, which `workersDev: false` leaves it without",
      );
      expect(
        await sweep([worker({ organism: { memoryMb: 512, tailscale: { tags: ["tag:web"] } } })]),
      ).toBeUndefined();
    });

    test("refuses `organism` on a Worker an `Organism.App` serves", async () => {
      expect(await sweep([worker({ organism: { memoryMb: 512 } }), app("Shop", api)])).toContain(
        "Worker Api: `organism` is supported only on a Worker that is its own App, not one an `Organism.App` serves or one no root reaches; set the App's own props",
      );
    });

    test("allows Consumers of any Worker its component deploys", async () => {
      expect(
        await sweep([worker({}), consumer("Jobs1", { scriptName: nameOf(api) })]),
      ).toBeUndefined();
      expect(
        await sweep([worker({}), helperOf({}), consumer("Jobs1", { scriptName: nameOf(helper) })], {
          Api: [bindsTo(helper)],
        }),
      ).toBeUndefined();
    });

    test("refuses a component Worker or its App taking the router's script name", async () => {
      expect(
        await sweep([worker({}), helperOf({ name: "organism-router" })], {
          Api: [bindsTo(helper)],
        }),
      ).toContain(
        "Worker Helper is named organism-router, which the router of its App deploys under",
      );
      // A Worker alone gets no router, so the name is free.
      expect(await sweep([worker({ name: "organism-router" })])).toBeUndefined();
    });
  });

  test("refuses a Worker reachable from two Apps' Primary Workers", async () => {
    expect(
      await sweep([worker({}), helperOf({}), app("Shop", api, [helper]), app("Admin", helper)], {
        Api: [bindsTo(helper)],
      }),
    ).toContain(
      "Worker Helper is reached from the Primary Workers of both App Shop and App Admin, but one Worker belongs to one App",
    );
  });

  test("refuses an App declared before the bindings that reach its Co-hosted Workers", async () => {
    expect(
      await sweep([worker({}), helperOf({}), app("Shop", api)], { Api: [bindsTo(helper)] }),
    ).toContain(
      "App Shop: its Primary Worker reaches Workers Helper through service bindings, but the App was declared when it reached none",
    );
  });

  test("allows crons on any Worker of an App with more than one, which its router fires", async () => {
    const cases: [Record<string, unknown>, Record<string, unknown>, Record<string, unknown[]>][] = [
      [{}, { crons: ["* * * * *"] }, {}],
      [{}, {}, { Helper: [{ sid: "Cron", data: { crons: ["* * * * *"] } }] }],
      [{ crons: ["* * * * *"] }, { crons: ["* * * * *"] }, {}],
    ];
    for (const [apiProps, props, binds] of cases) {
      expect(
        await sweep([worker(apiProps), helperOf(props), app("Shop", api, [helper])], {
          Api: [bindsTo(helper)],
          ...binds,
        }),
      ).toBeUndefined();
    }
  });

  test("tells a routed App's Workers from a single-Worker App's", () => {
    const admin = resource(workerOf("Admin"));
    const stack = {
      resources: Object.fromEntries(
        [
          api,
          helper,
          admin,
          resource(app("Shop", api, [helper])),
          resource(app("Back", admin)),
        ].map((r) => [r.FQN, r]),
      ),
      bindings: { Api: [bindsTo(helper)] },
    };
    expect(isRoutedWorker(stack, "Api")).toBe(true);
    expect(isRoutedWorker(stack, "Helper")).toBe(true);
    expect(isRoutedWorker(stack, "Admin")).toBe(false);
  });

  test("refuses an export or service binding taking the reserved scheduled entrypoint", async () => {
    expect(await sweep([worker({ exports: { __OrganismScheduled: {} } })])).toContain(
      "Worker Api: export __OrganismScheduled takes a name organism reserves",
    );
    expect(
      await sweep([worker({}), helperOf({}), app("Shop", api, [helper])], {
        Api: [
          {
            sid: "Helper",
            data: {
              bindings: [
                {
                  type: "service",
                  name: "Helper",
                  service: nameOf(helper),
                  entrypoint: "__OrganismScheduled",
                },
              ],
            },
          },
        ],
      }),
    ).toContain(
      "Worker Api: service binding Helper reaches the entrypoint __OrganismScheduled, which organism reserves",
    );
  });

  // An App declared as `app` does, with its Worker Services and a pinned name.
  const appWith = (
    id: string,
    worker: object,
    cohosted: object[],
    Props: Record<string, unknown>,
  ): Declared => ({ Type: "Organism.App", id, Props: { worker, cohosted, ...Props } });

  test("allows Worker Services naming an App's Workers", async () => {
    expect(
      await sweep(
        [
          worker({}),
          helperOf({}),
          appWith("Shop", api, [helper], { workerServices: { greeter: helper, api } }),
        ],
        { Api: [bindsTo(helper)] },
      ),
    ).toBeUndefined();
  });

  test("refuses a Worker Service that is invalid, taken, or names no Worker of its App", async () => {
    const other = resource(workerOf("Other"));
    const cases: [Declared[], string][] = [
      [
        [appWith("Shop", api, [helper], { workerServices: { Greeter: helper } })],
        'App Shop: Worker Service "Greeter" is not a valid Service name',
      ],
      [
        [
          appWith("Shop", api, [helper], { workerServices: { greeter: helper } }),
          appWith("Back", other, [], { name: "greeter" }),
        ],
        "App Shop: Worker Service greeter is also App Back's name",
      ],
      [
        [
          appWith("Shop", api, [helper], { workerServices: { greeter: helper } }),
          appWith("Back", other, [], { workerServices: { greeter: other } }),
        ],
        "App Back: Worker Service greeter is also a Worker Service of App Shop",
      ],
      [
        [
          appWith("Shop", api, [helper], { workerServices: { other } }),
          appWith("Back", other, [], {}),
        ],
        "App Shop: Worker Service other names Worker Other, which isn't one of the App's Workers",
      ],
      [
        [
          appWith("Shop", api, [helper], { workerServices: { greeter: helper } }),
          appWith("Back", other, [], {
            workerServices: { "test-shop-unit-0123456789abcdef": other },
          }),
        ],
        "App Back: Worker Service test-shop-unit-0123456789abcdef starts like the name generated for App Shop",
      ],
      [
        [appWith("Shop", api, [helper], { name: "organism-router" })],
        "App Shop has more than one Worker, so its router deploys under the script organism-router",
      ],
    ];
    for (const [apps, refusal] of cases) {
      expect(
        await sweep([worker({}), helperOf({}), workerOf("Other"), ...apps], {
          Api: [bindsTo(helper)],
        }),
      ).toContain(refusal);
    }
    expect(
      await sweep([worker({}), helperOf({ name: "organism-router" }), app("Shop", api, [helper])], {
        Api: [bindsTo(helper)],
      }),
    ).toContain("App Shop: Worker Helper is named organism-router");
    // A single-Worker App gets no router, so the name is free.
    expect(await sweep([worker({ name: "organism-router" }), app("Shop", api)])).toBeUndefined();
  });

  // A Durable Object binding of class `className`, hosted by the Worker its
  // `scriptName` names, if any.
  const counter = (scriptName?: unknown, className = "Counter") => ({
    sid: className,
    data: {
      bindings: [{ type: "durable_object_namespace", name: className, className, scriptName }],
    },
  });

  test("refuses a Durable Object of a Worker whose name this plan creates", async () => {
    const refusal = await sweep(
      [worker({}), helperOf({}), app("Shop", api), app("Admin", helper)],
      {
        Api: [counter(nameOf(helper))],
        Helper: [counter()],
      },
    );
    expect(refusal).toContain(
      "Worker Api: Durable Object binding Counter reaches class Counter on another Worker (Helper)",
    );
    expect(refusal).toContain(
      "expose RPC methods on Helper that use it and call them through `bindWorker`",
    );
    expect(
      await sweep([worker({}), helperOf({ name: "helper" }), app("Shop", api)], {
        Api: [counter("helper")],
      }),
    ).toContain("Durable Object binding Counter reaches class Counter on another Worker (Helper)");
  });

  test("allows a Durable Object bound through its own Worker", async () => {
    expect(
      await sweep([worker({}), app("Shop", api)], { Api: [counter(nameOf(api)), counter()] }),
    ).toBeUndefined();
  });

  test("refuses two of an App's Workers hosting one Durable Object class", async () => {
    const binds = {
      Api: [counter(), bindsTo(helper)],
      Helper: [counter(nameOf(helper))],
    };
    const refusal = await sweep([worker({}), helperOf({}), app("Shop", api, [helper])], binds);
    expect(refusal).toContain(
      "App Shop: Workers Helper and Api both host Durable Object class Counter",
    );
    expect(refusal).toContain("call them through `bindWorker`");
  });

  test("refuses a Durable Object class hosted by a Worker two hops from the Primary Worker", async () => {
    const [b, c] = [resource(workerOf("B")), resource(workerOf("C"))];
    const refusal = await sweep(
      [worker({}), workerOf("B"), workerOf("C"), app("Shop", api, [c, b])],
      {
        Api: [counter(), bindsTo(b)],
        B: [bindsTo(c)],
        C: [counter()],
      },
    );
    expect(refusal).toContain("App Shop: Workers C and Api both host Durable Object class Counter");
  });

  test("allows two Apps' Workers hosting one Durable Object class", async () => {
    expect(
      await sweep([worker({}), helperOf({}), app("Shop", api), app("Admin", helper)], {
        Api: [counter()],
        Helper: [counter()],
      }),
    ).toBeUndefined();
  });

  test("allows crons on a Primary Worker", async () => {
    expect(await sweep([worker({ crons: ["* * * * *"] }), app("Shop", api)])).toBeUndefined();
  });

  test("allows Consumers of a Primary Worker", async () => {
    expect(
      await sweep([worker({}), app("Shop", api), consumer("Jobs1", { scriptName: nameOf(api) })]),
    ).toBeUndefined();
    expect(
      await sweep([
        worker({ name: "shop" }),
        app("Shop", api),
        consumer("Jobs1", { scriptName: "shop" }),
      ]),
    ).toBeUndefined();
  });

  test("refuses Consumers that no Primary Worker runs", async () => {
    expect(await sweep([worker({}), consumer("Jobs1", { scriptName: "elsewhere" })])).toContain(
      "Queue Consumer Jobs1: `scriptName` must be the `workerName` of a Worker in this stack",
    );
    expect(
      await sweep(
        [
          worker({}),
          helperOf({}),
          app("Shop", api, [helper]),
          consumer("Jobs1", { scriptName: nameOf(helper) }),
        ],
        { Api: [bindsTo(helper)] },
      ),
    ).toContain("Queue Consumer Jobs1: Worker Helper is no App's Primary Worker");
    // Two roots sharing a callee deploy it.
    expect(
      await sweep(
        [
          worker({}),
          helperOf({}),
          workerOf("Admin"),
          consumer("Jobs1", { scriptName: nameOf(helper) }),
        ],
        { Api: [bindsTo(helper)], Admin: [bindsTo(helper)] },
      ),
    ).toBeUndefined();
    // A cycle with no root isn't deployed yet.
    expect(
      await sweep([worker({}), helperOf({}), consumer("Jobs1", { scriptName: nameOf(helper) })], {
        Api: [bindsTo(helper)],
        Helper: [bindsTo(api)],
      }),
    ).toContain(
      "Queue Consumer Jobs1: Worker Helper is joined through service bindings to Workers no root reaches",
    );
  });

  test("refuses two Consumers of one queue", async () => {
    expect(
      await sweep([
        worker({}),
        helperOf({}),
        app("Shop", api),
        app("Admin", helper),
        consumer("Jobs1", { scriptName: nameOf(api) }),
        consumer("Jobs2", { scriptName: nameOf(helper) }),
      ]),
    ).toContain("Queue Consumers Jobs1 and Jobs2 consume the same queue");
  });
});

describe("refuseUnsupported for Containers", () => {
  const api = resource({ Type: "Cloudflare.Worker", id: "Api", Props: { main: "./api.ts" } });
  const container = (Props: Record<string, unknown>): Declared => ({
    Type: "Cloudflare.Container",
    id: "Box",
    Props,
  });
  const app = (Props: Record<string, unknown>): Declared => ({
    Type: "Organism.App",
    id: "Shop",
    Props: { worker: api, ...Props },
  });
  // The Worker's rows as Alchemy's Container binding records them.
  const bound = (box: Declared) => ({
    Api: [
      {
        sid: "Box",
        data: {
          bindings: [{ type: "durable_object_namespace", name: "Box", className: "Box" }],
          containers: [
            {
              className: "Box",
              hash: new Output.PropExpr(Output.of(resource(box) as any), "hash"),
            },
          ],
        },
      },
    ],
  });
  const image = "docker.io/library/busybox:1.37";

  test("allows a registry image", async () => {
    const box = container({ image, instanceType: "basic", maxInstances: 2 });
    expect(await sweep([worker({}), box, app({ memoryMb: 1280 })], bound(box))).toBeUndefined();
  });

  test("refuses a Dockerfile, a build and Cloudflare's registry", async () => {
    for (const [Props, message] of [
      [{ context: "./box" }, "`context` builds the image from a Dockerfile"],
      [{ dockerfile: "Dockerfile" }, "`dockerfile` builds the image from a Dockerfile"],
      [{ main: "./box.ts" }, "`main` builds an image from an Effect program"],
      [{ image: "./Dockerfile" }, "is a Dockerfile or a file path"],
      [{ image: "registry.cloudflare.com/acct/box:1" }, "is in Cloudflare's registry"],
    ] as const) {
      const refusal = await sweep([worker({}), container(Props)]);
      expect(refusal).toContain("Organism: Container Box: ");
      expect(refusal).toContain(message);
      expect(refusal).toContain("the Organism needs an image its host can pull");
    }
  });

  test("refuses Cloudflare's registry behind an explicit port", async () => {
    expect(await sweep([container({ image: "registry.cloudflare.com:443/acct/box:1" })])).toContain(
      "is in Cloudflare's registry",
    );
  });

  test("refuses two Containers bound to one class, naming both", async () => {
    const one = container({ image });
    const two = { ...container({ image: "docker.io/library/busybox:1.36" }), id: "Other" };
    const hashOf = (box: Declared) => new Output.PropExpr(Output.of(resource(box) as any), "hash");
    const binds = {
      Api: [
        {
          sid: "One",
          data: {
            bindings: [{ type: "durable_object_namespace", name: "One", className: "Box" }],
            containers: [{ className: "Box", hash: hashOf(one) }],
          },
        },
        {
          sid: "Two",
          data: {
            bindings: [{ type: "durable_object_namespace", name: "Two", className: "Box" }],
            containers: [{ className: "Box", hash: hashOf(two) }],
          },
        },
      ],
    };
    expect(await sweep([worker({}), one, two], binds)).toContain(
      "Container class Box is declared by two Containers (Box and Other)",
    );
    // One Container bound twice is one declaration.
    expect(await sweep([worker({}), one], { Api: [...bound(one).Api, ...bound(one).Api] })).toBe(
      undefined,
    );
  });

  test("refuses settings celld can't honor", async () => {
    expect(await sweep([container({ image, instanceType: "huge" })])).toContain(
      'instance type "huge" is not one celld knows',
    );
    expect(await sweep([container({ image, vcpu: 2 })])).toContain(
      "`vcpu` is not supported by an Organism",
    );
  });

  test("refuses an instance type larger than the App's Node memory", async () => {
    const box = container({ image, instanceType: "basic" });
    expect(await sweep([worker({}), box, app({ memoryMb: 1024 })], bound(box))).toContain(
      "App Shop: its Node has 1024 MB of memory, but Container Box's instance type basic needs 1280 MB",
    );
    const lite = container({ image });
    expect(await sweep([worker({}), lite, app({ memoryMb: 511 })], bound(lite))).toContain(
      "instance type lite needs 512 MB",
    );
    // An automatic share is organismd's to check.
    expect(await sweep([worker({}), box, app({})], bound(box))).toBeUndefined();
  });

  test("refuses an instance type larger than a Worker's `organism.memoryMb`", async () => {
    const box = container({ image, instanceType: "basic" });
    expect(await sweep([worker({ organism: { memoryMb: 1024 } }), box], bound(box))).toContain(
      "App of Worker Api: its Node has 1024 MB of memory (`organism.memoryMb`), but Container Box's instance type basic needs 1280 MB",
    );
    expect(
      await sweep([worker({ organism: { memoryMb: 1280 } }), box], bound(box)),
    ).toBeUndefined();
    expect(await sweep([worker({}), box], bound(box))).toBeUndefined();
  });
});

describe("refuseUnsupported", () => {
  test("skips only the values that wait on another resource", async () => {
    expect(
      await sweep([worker({ main: pending, name: pending, domain: pending })]),
    ).toBeUndefined();
    expect(
      await sweep([worker({ tags: [pending] })], {
        Api: [{ sid: "Ai", data: { bindings: [{ type: "ai", name: "Ai" }] } }],
      }),
    ).toContain("binding Ai has type `ai`");
    expect(
      await sweep([worker({})], {
        Api: [
          {
            sid: "Files",
            data: {
              bindings: [
                { type: "r2_bucket", name: "Files", bucketName: pending, jurisdiction: pending },
              ],
            },
          },
        ],
      }),
    ).toBeUndefined();
  });
});

describe("refuseUnsupported for a Container image naming a Worker's file", () => {
  const bound = (image: string) => {
    const box = resource({ Type: "Cloudflare.Container", id: "Box", Props: { image } });
    return {
      box: { Type: box.Type, id: "Box", Props: { image } },
      bindings: {
        Api: [
          {
            sid: "Box",
            data: {
              bindings: [{ type: "durable_object_namespace", name: "Box", className: "Box" }],
              containers: [
                { className: "Box", hash: new Output.PropExpr(Output.of(box as any), "hash") },
              ],
            },
          },
        ],
      },
    };
  };

  test("refuses wrangler.json and the module a plan knows it builds", async () => {
    for (const image of ["wrangler.json", "entry.js"]) {
      const { box, bindings } = bound(image);
      expect(await sweep([worker({}), box], bindings)).toContain(
        `Worker Api: Container class Box: image ${JSON.stringify(image)} is a Dockerfile or a file path`,
      );
    }
    // The Artifact names the module by its file name alone, so a directory
    // in the pattern collides only with the file name.
    for (const [image, refused] of [
      ["worker.js", true],
      ["library/worker.js", false],
    ] as const) {
      const { box, bindings } = bound(image);
      const refusal = await sweep(
        [worker({ build: { output: { entryFileNames: "library/worker.js" } } }), box],
        bindings,
      );
      if (refused) {
        expect(refusal).toContain(`image ${JSON.stringify(image)} is a Dockerfile or a file path`);
      } else {
        expect(refusal).toBeUndefined();
      }
    }
    const { box, bindings } = bound("worker.js");
    expect(
      await sweep([worker({ build: { output: { entryFileNames: "worker.js" } } }), box], bindings),
    ).toContain('image "worker.js" is a Dockerfile or a file path');
  });
});

describe("refuseUnsupported for an App's service tags", () => {
  const shop = (Props: Record<string, unknown>): Declared => ({
    Type: "Organism.App",
    id: "Shop",
    Props: { worker: pending, ...Props },
  });

  test("allows tags and no tags", async () => {
    expect(await sweep([shop({})])).toBeUndefined();
    expect(await sweep([shop({ tailscale: {} })])).toBeUndefined();
    expect(await sweep([shop({ tailscale: { tags: ["tag:shop", "tag:web-1"] } })])).toBeUndefined();
  });

  test("refuses a value that isn't a tag, naming it", async () => {
    for (const tag of ["shop", "tag:", "tag:1shop", "tag:a_b", "TAG:shop"]) {
      expect(await sweep([shop({ tailscale: { tags: ["tag:ok", tag] } })])).toContain(
        `App Shop: \`tailscale.tags\`: ${JSON.stringify(tag)} is not a tag`,
      );
    }
    expect(await sweep([shop({ tailscale: { tags: [] } })])).toContain(
      "`tailscale.tags` must name at least one tag",
    );
  });

  test("checks an App whose other props wait on another resource", async () => {
    expect(await sweep([shop({ tailscale: { tags: [pending, "shop"] } })])).toContain(
      '"shop" is not a tag',
    );
    expect(await sweep([shop({ tailscale: { tags: pending } })])).toBeUndefined();
    expect(
      await sweep([
        shop({ tailscale: { tags: [Output.literal("tag:a").pipe(Output.map(() => "bad"))] } }),
      ]),
    ).toContain('"bad" is not a tag');
  });
});

describe("refuseUnsupported for an App's public hostname", () => {
  const shop = (Props: Record<string, unknown>): Declared => ({
    Type: "Organism.App",
    id: "Shop",
    Props: { worker: pending, ...Props },
  });

  test("allows a DNS name, or no hostname", async () => {
    expect(await sweep([shop({ public: {} })])).toBeUndefined();
    for (const hostname of ["shop.example.com", "Store.Example.com.", "a-1.b"]) {
      expect(await sweep([shop({ public: { hostname } })])).toBeUndefined();
    }
  });

  test("refuses a hostname that isn't a DNS name, naming it", async () => {
    const long = `${Array.from({ length: 4 }, () => "a".repeat(63)).join(".")}.com`;
    for (const hostname of [
      "",
      ".",
      "a..b",
      "-a.b",
      "a-.b",
      "a_b.c",
      "a b.c",
      "a".repeat(64),
      long,
    ]) {
      expect(await sweep([shop({ public: { hostname } })])).toContain(
        `App Shop: \`public.hostname\`: ${JSON.stringify(hostname)} is not a valid DNS name`,
      );
    }
    expect(await sweep([shop({ public: { hostname: 1 } })])).toContain(
      "`public.hostname`: 1 is not a valid DNS name",
    );
  });

  test("checks a hostname from an expression, and skips one waiting on another resource", async () => {
    expect(await sweep([shop({ public: { hostname: pending } })])).toBeUndefined();
    expect(await sweep([shop({ public: pending })])).toBeUndefined();
    expect(
      await sweep([
        shop({
          public: { hostname: Output.literal("ok.example.com").pipe(Output.map(() => "a_b")) },
        }),
      ]),
    ).toContain('"a_b" is not a valid DNS name');
  });
});

describe("refuseUnsupported for an asset-only Worker", () => {
  test("allows a Worker with assets and no main", async () => {
    expect(
      await sweep([
        worker({
          main: undefined,
          assets: { directory: pending, notFoundHandling: "single-page-application" },
        }),
      ]),
    ).toBeUndefined();
  });

  test("refuses a Worker with neither main nor assets", async () => {
    expect(await sweep([worker({ main: undefined })])).toContain(
      "Worker Api: `main` is required, or `assets` for an asset-only Worker",
    );
  });

  test("refuses `run_worker_first` on a Worker with no main, at plan time", async () => {
    for (const runWorkerFirst of [true, ["/api/*"]]) {
      expect(
        await sweep([
          worker({ main: undefined, assets: { directory: "./public", runWorkerFirst } }),
        ]),
      ).toContain(
        "Worker Api: `assets.runWorkerFirst` is not supported on an asset-only Worker, which runs no code",
      );
    }
  });
});

describe("refuseUnsupported for a Website's source", () => {
  test("allows a Vite Website, which has no main", async () => {
    expect(
      await sweep([worker({ main: undefined, vite: { rootDir: ".", viteEnvironments: {} } })]),
    ).toBeUndefined();
  });

  test("allows an Astro Website, whose source provider names its entry", async () => {
    expect(
      await sweep([
        worker({
          main: undefined,
          source: { provider: "@alchemy.run/frontend-frameworks/astro/source", options: {} },
        }),
      ]),
    ).toBeUndefined();
  });

  test("refuses a source provider an Organism doesn't build, naming it", async () => {
    expect(
      await sweep([
        worker({
          main: undefined,
          source: { provider: "@alchemy.run/frontend-frameworks/nuxt/source", options: {} },
        }),
      ]),
    ).toContain(
      "Worker Api: source provider @alchemy.run/frontend-frameworks/nuxt/source is not supported by an Organism",
    );
  });
});

describe("refuseUnsupported for a Worker's domain", () => {
  test("allows a hostname, or one with aliases, on a lone Worker", async () => {
    expect(await sweep([worker({ domain: "shop.example.test" })])).toBeUndefined();
    expect(
      await sweep([
        worker({ domain: { name: "shop.example.test", aliases: ["www.example.test"] } }),
      ]),
    ).toBeUndefined();
    expect(await sweep([worker({ domain: { name: "shop.example.test", redirects: [] } })])).toBe(
      undefined,
    );
    expect(await sweep([worker({ workersDev: { enabled: true, previewsEnabled: false } })])).toBe(
      undefined,
    );
  });

  test("refuses what an Organism can't serve, naming the Worker and prop", async () => {
    for (const [domain, prop] of [
      [{ name: "shop.example.test", redirects: ["old.example.test"] }, "domain.redirects"],
      [{ name: "shop.example.test", zoneId: "z" }, "domain.zoneId"],
      [{ name: "shop.example.test", zoneName: "example.test" }, "domain.zoneName"],
      [{ name: "shop.example.test", zone: "example.test" }, "domain.zone"],
      [{ name: "shop.example.test", previews: true }, "domain.previews"],
    ] as const) {
      expect(await sweep([worker({ domain })])).toContain(
        `Worker Api: \`${prop}\` is not supported by an Organism`,
      );
    }
    expect(await sweep([worker({ workersDev: { previewsEnabled: true } })])).toContain(
      "Worker Api: `workersDev.previewsEnabled` is not supported by an Organism",
    );
  });

  test("refuses a hostname that isn't a DNS name, naming it", async () => {
    expect(await sweep([worker({ domain: "a_b.example.test" })])).toContain(
      'Worker Api: `domain`: "a_b.example.test" is not a valid DNS name',
    );
    expect(
      await sweep([worker({ domain: { name: "shop.example.test", aliases: ["a b"] } })]),
    ).toContain('Worker Api: `domain.aliases`: "a b" is not a valid DNS name');
  });

  test("refuses a domain on a Worker an Organism.App serves", async () => {
    const api = resource(worker({ domain: "shop.example.test" }));
    expect(
      await sweep([
        worker({ domain: "shop.example.test" }),
        {
          Type: "Organism.App",
          id: "Shop",
          Props: { worker: api, cohosted: [] },
        },
      ]),
    ).toContain("Worker Api: `domain` is supported only on a Worker that is its own App");
  });

  test("allows a domain on any Worker of a component", async () => {
    const helper = resource({ Type: "Cloudflare.Worker", id: "Helper", Props: { main: "./h.ts" } });
    const service = new Output.PropExpr(Output.of(helper as any), "workerName");
    expect(
      await sweep(
        [
          worker({}),
          {
            Type: "Cloudflare.Worker",
            id: "Helper",
            Props: { main: "./h.ts", domain: "h.example.test" },
          },
        ],
        { Api: [{ sid: "Helper", data: { bindings: [{ type: "service", name: "H", service }] } }] },
      ),
    ).toBeUndefined();
  });

  test("allows a domain on each of two roots sharing a callee", async () => {
    const helper = resource({ Type: "Cloudflare.Worker", id: "Helper", Props: { main: "./h.ts" } });
    const service = new Output.PropExpr(Output.of(helper as any), "workerName");
    const binding = {
      sid: "Helper",
      data: { bindings: [{ type: "service", name: "H", service }] },
    };
    expect(
      await sweep(
        [
          worker({ domain: "shop.example.test" }),
          {
            Type: "Cloudflare.Worker",
            id: "Admin",
            Props: { main: "./a.ts", domain: "admin.example.test" },
          },
          { Type: "Cloudflare.Worker", id: "Helper", Props: { main: "./h.ts" } },
        ],
        { Api: [binding], Admin: [binding] },
      ),
    ).toBeUndefined();
  });

  test("allows `organism` settings on each of two roots sharing a callee", async () => {
    const helper = resource({ Type: "Cloudflare.Worker", id: "Helper", Props: { main: "./h.ts" } });
    const service = new Output.PropExpr(Output.of(helper as any), "workerName");
    const binding = {
      sid: "Helper",
      data: { bindings: [{ type: "service", name: "H", service }] },
    };
    expect(
      await sweep(
        [
          worker({ organism: { memoryMb: 512 } }),
          {
            Type: "Cloudflare.Worker",
            id: "Admin",
            Props: { main: "./a.ts", organism: { memoryMb: 512 } },
          },
          { Type: "Cloudflare.Worker", id: "Helper", Props: { main: "./h.ts" } },
        ],
        { Api: [binding], Admin: [binding] },
      ),
    ).toBeUndefined();
  });
});

describe("refuseUnsupported for Workers moving between Apps", () => {
  const workerOf = (id: string): Declared => ({
    Type: "Cloudflare.Worker",
    id,
    Props: { main: `./${id}.ts` },
  });
  const declaredBinding = (name: string, target: string) => ({
    sid: name,
    data: {
      bindings: [
        {
          type: "service",
          name,
          service: new Output.PropExpr(Output.of(resource(workerOf(target)) as any), "workerName"),
        },
      ],
    },
  });
  /**
   * A Worker as a deploy recorded it: its script is its ID in lowercase, it
   * binds `binds` (binding name to Worker ID), and `organism` is its
   * `organism` attribute.
   */
  const deployed = (
    id: string,
    organism: Record<string, unknown>,
    binds: Record<string, string> = {},
  ) => ({
    [id]: {
      resourceType: "Cloudflare.Worker",
      fqn: id,
      logicalId: id,
      instanceId: `${id}-instance`,
      providerVersion: 0,
      status: "created",
      downstream: [],
      bindings: Object.entries(binds).map(([name, target]) => ({
        sid: name,
        data: { bindings: [{ type: "service", name, service: target.toLowerCase() }] },
      })),
      props: {},
      attr: { workerName: id.toLowerCase(), organism },
    },
  });

  test("refuses a new binding joining two deployed Apps, naming the Workers and binding", async () => {
    const refusal = await sweep(
      [workerOf("Api"), workerOf("Mail")],
      { Api: [declaredBinding("MAIL", "Mail")] },
      {
        ...deployed("Api", { app: "api", anchor: true, commits: true }),
        ...deployed("Mail", { app: "mail", anchor: true, commits: true }),
      },
    );
    expect(refusal).toContain("Workers Api and Mail");
    expect(refusal).toContain("Apps api and mail");
    expect(refusal).toContain("binding MAIL of Worker Api");
  });

  test("finds the App of a member that recorded none through the Worker that Commits it", async () => {
    // Greeter was deployed with Api's App before that App had a name, so
    // only Api's record says which App Greeter is in.
    const refusal = await sweep(
      [workerOf("Api"), workerOf("Greeter"), workerOf("Mail")],
      {
        Api: [declaredBinding("GREETER", "Greeter")],
        Mail: [declaredBinding("GREETER", "Greeter")],
      },
      {
        ...deployed(
          "Api",
          { app: "api", anchor: true, commits: true, members: ["Greeter", "Api"] },
          { GREETER: "Greeter" },
        ),
        ...deployed("Greeter", { app: undefined, anchor: false, commits: false }),
        ...deployed("Mail", { app: "mail", anchor: true, commits: true }),
      },
    );
    expect(refusal).toContain("Apps api and mail");
    expect(refusal).toContain("binding GREETER of Worker Mail");
  });

  test("refuses a removed binding splitting a deployed App, naming the Workers and binding", async () => {
    const refusal = await sweep(
      [workerOf("Api"), workerOf("Greeter")],
      {},
      {
        ...deployed(
          "Api",
          { app: "api", anchor: true, commits: true, members: ["Greeter", "Api"] },
          { GREETER: "Greeter" },
        ),
        ...deployed("Greeter", { app: "api", anchor: false, commits: false }),
      },
    );
    expect(refusal).toContain("App api");
    expect(refusal).toContain("Workers Api and Greeter");
    expect(refusal).toContain("binding GREETER of Worker Api");
  });

  test("refuses removing the only Worker joining others of a deployed App, naming it", async () => {
    const refusal = await sweep(
      [workerOf("Api"), workerOf("Greeter")],
      {},
      {
        ...deployed(
          "Front",
          { app: "front", anchor: true, commits: true, members: ["Api", "Greeter", "Front"] },
          { API: "Api", GREETER: "Greeter" },
        ),
        ...deployed("Api", { app: "front", anchor: false, commits: false }),
        ...deployed("Greeter", { app: "front", anchor: false, commits: false }),
      },
    );
    expect(refusal).toContain("App front");
    expect(refusal).toContain("Workers Api and Greeter");
    expect(refusal).toContain("removing Worker Front");
  });

  test("allows removing a leaf or the anchor, and a new Worker joining a deployed App", async () => {
    const front = deployed(
      "Front",
      { app: "front", anchor: true, commits: true, members: ["Api", "Leaf", "Front"] },
      { API: "Api", LEAF: "Leaf" },
    );
    const members = {
      ...deployed("Api", { app: "front", anchor: false, commits: false }),
      ...deployed("Leaf", { app: undefined, anchor: false, commits: false }),
    };
    // Leaf goes; Front and Api stay joined.
    expect(
      await sweep(
        [workerOf("Front"), workerOf("Api")],
        { Front: [declaredBinding("API", "Api")] },
        { ...front, ...members },
      ),
    ).toBeUndefined();
    // The anchor goes; Api and Leaf stay joined through Api.
    expect(
      await sweep(
        [workerOf("Api"), workerOf("Leaf")],
        { Api: [declaredBinding("LEAF", "Leaf")] },
        { ...front, ...members },
      ),
    ).toBeUndefined();
    // A new caller joins the App.
    expect(
      await sweep(
        [workerOf("Front"), workerOf("Api"), workerOf("Leaf"), workerOf("Admin")],
        {
          Front: [declaredBinding("API", "Api"), declaredBinding("LEAF", "Leaf")],
          Admin: [declaredBinding("FRONT", "Front")],
        },
        { ...front, ...members },
      ),
    ).toBeUndefined();
  });
});

describe("refuseUnsupported for a Worker's own URL", () => {
  // `Cloudflare.Worker.URL` in `env`, or yielded, as the stock binding layer
  // records it.
  const selfUrl = {
    Api: [{ sid: "PUBLIC_URL", data: { bindings: [{ type: "self_url", name: "PUBLIC_URL" }] } }],
  };

  test("allows Worker.URL on a lone Worker with its own Service or a domain", async () => {
    expect(await sweep([worker({})], selfUrl)).toBeUndefined();
    expect(
      await sweep([worker({ workersDev: false, domain: "shop.example.test" })], selfUrl),
    ).toBeUndefined();
  });

  test("refuses Worker.URL on a Worker with no URL of its own, naming the Worker", async () => {
    for (const workersDev of [false, { enabled: false }]) {
      expect(await sweep([worker({ workersDev })], selfUrl)).toContain(
        "Worker Api: `Worker.URL` (PUBLIC_URL) needs a URL of the Worker's own; leave `workersDev` on or set a `domain`",
      );
    }
  });

  test("refuses Worker.URL on a Worker an Organism.App serves", async () => {
    const api = resource(worker({}));
    expect(
      await sweep(
        [worker({}), { Type: "Organism.App", id: "Shop", Props: { worker: api, cohosted: [] } }],
        selfUrl,
      ),
    ).toContain(
      "Worker Api: `Worker.URL` (PUBLIC_URL) is supported only on a Worker that is its own App",
    );
  });
});
