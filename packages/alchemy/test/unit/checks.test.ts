import { describe, expect, test } from "bun:test";
import { BunServices } from "@effect/platform-bun";
import * as Output from "alchemy/Output";
import { Stack } from "alchemy/Stack";
import * as Effect from "effect/Effect";
import * as Exit from "effect/Exit";
import * as Redacted from "effect/Redacted";
import { refuseUnsupported } from "../../src/checks.ts";

type Declared = { Type: string; id: string; Props: Record<string, unknown> };

const resource = ({ Type, id, Props }: Declared) => ({ Type, FQN: id, LogicalId: id, Props });

// A value that waits on another resource's output, like `cache.namespaceId`
// for a KV namespace the plan creates.
const cache = resource({ Type: "Cloudflare.KV.Namespace", id: "Cache", Props: {} });
const pending = new Output.PropExpr(Output.of(cache as any), "namespaceId");

/**
 * The sweep's refusal for a stack of `declared` resources, or `undefined`.
 */
const sweep = async (declared: Declared[], bindings: Record<string, unknown[]> = {}) => {
  const resources = Object.fromEntries([cache, ...declared.map(resource)].map((r) => [r.FQN, r]));
  const exit = await Effect.runPromiseExit(
    refuseUnsupported().pipe(
      Effect.provide(BunServices.layer),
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
  const app = (id: string, worker: object): Declared => ({
    Type: "Organism.App",
    id,
    Props: { worker },
  });
  const consumer = (id: string, Props: Record<string, unknown>): Declared => ({
    Type: "Cloudflare.Queues.Consumer",
    id,
    Props: { queueId: new Output.PropExpr(Output.of(jobs as any), "queueId"), ...Props },
  });

  test("refuses a service binding to another Worker", async () => {
    const binds = {
      Api: [
        {
          sid: "Helper",
          data: { bindings: [{ type: "service", name: "Helper", service: nameOf(helper) }] },
        },
      ],
    };
    expect(await sweep([worker({}), helperOf({}), app("Shop", api)], binds)).toContain(
      "Worker Api: service binding Helper reaches another Worker, but Co-hosted Workers are not supported on an Organism in v1",
    );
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
      Api: [
        counter(),
        {
          sid: "Helper",
          data: { bindings: [{ type: "service", name: "Helper", service: nameOf(helper) }] },
        },
      ],
      Helper: [counter(nameOf(helper))],
    };
    const refusal = await sweep([worker({}), helperOf({}), app("Shop", api)], binds);
    expect(refusal).toContain(
      "App Shop: Workers Api and Helper both host Durable Object class Counter",
    );
    expect(refusal).toContain("call them through `bindWorker`");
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
      await sweep([
        worker({}),
        helperOf({}),
        app("Shop", api),
        consumer("Jobs1", { scriptName: nameOf(helper) }),
      ]),
    ).toContain("Queue Consumer Jobs1: Worker Helper is no App's Primary Worker");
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
