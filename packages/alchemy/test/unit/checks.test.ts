import { afterAll, describe, expect, test } from "bun:test";
import { mkdirSync, mkdtempSync, rmSync, writeFileSync } from "node:fs";
import { tmpdir } from "node:os";
import path from "node:path";
import { BunServices } from "@effect/platform-bun";
import { ArtifactStore, createArtifactStore } from "alchemy/Artifacts";
import { AuthProvidersLive } from "alchemy/Auth/Registry";
import { deploy } from "alchemy/Deploy";
import { evalStack } from "alchemy/EvalStack";
import { layerNonInteractive } from "alchemy/Interaction";
import * as Output from "alchemy/Output";
import { Stack } from "alchemy/Stack";
import { inMemoryState } from "alchemy/State";
import * as Effect from "effect/Effect";
import * as Exit from "effect/Exit";
import * as Layer from "effect/Layer";
import * as Logger from "effect/Logger";
import * as Redacted from "effect/Redacted";
import { AWAITS_DATA } from "../../src/bindings.ts";
import { pinnedNameRefusal, refuseUnsupported, workerAccessWithin } from "../../src/checks.ts";
import {
  awaitNamedCallees,
  componentOf,
  localAccessId,
  reachedWorkersOf,
} from "../../src/graph.ts";
import { accessStack } from "./fixtures/access-stack.ts";

type Declared = { Type: string; id: string; Props: Record<string, unknown> };

const resource = ({ Type, id, Props }: Declared) => ({ Type, FQN: id, LogicalId: id, Props });

/**
 * Every order of `items`.
 */
const permutationsOf = <T>(items: readonly T[]): T[][] =>
  items.length === 0
    ? [[]]
    : items.flatMap((item, index) =>
        permutationsOf(items.toSpliced(index, 1)).map((rest) => [item, ...rest]),
      );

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

test("skips an env value that waits on another resource, and still checks the rest", async () => {
  const worker: Declared = { Type: "Cloudflare.Worker", id: "Api", Props: { main: "./api.ts" } };
  // `null` is how State records one a deploy was still waiting on.
  const waiting = { sid: "TOKEN", data: { bindings: [pending, null] } };
  expect(await sweep([worker], { Api: [waiting] })).toBeUndefined();
  const browser = { sid: "B", data: { bindings: [{ type: "browser", name: "B" }] } };
  expect(await sweep([worker], { Api: [waiting, browser] })).toContain("type `browser`");
});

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

  test("allows assets and refuses routing organismd doesn't take", async () => {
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

const accessTestServices = Layer.mergeAll(
  AuthProvidersLive,
  inMemoryState(),
  layerNonInteractive(),
  Layer.sync(ArtifactStore, createArtifactStore),
);

describe("local Worker Access declarations", () => {
  test("allows worker-first asset routes with a gate", async () => {
    const access = { policies: [{ decision: "allow", include: ["everyone"] }] };
    for (const runWorkerFirst of [true, ["/first/*"]]) {
      expect(
        await sweep([worker({ access, assets: { directory: "./public", runWorkerFirst } })]),
      ).toBeUndefined();
    }
  });

  test("stock Worker props resolve nested outputs to the same policy as inline rules", async () => {
    const plan = (domain: string) =>
      Effect.runPromise(
        evalStack(
          accessStack(domain),
          (stack) =>
            Effect.gen(function* () {
              expect(stack.resources["Referenced/Access"]?.Type).toBe(
                "Cloudflare.Access.Application",
              );
              const referenced = yield* workerAccessWithin(stack, "Referenced");
              const inline = yield* workerAccessWithin(stack, "Inline");
              const independent = yield* workerAccessWithin(stack, "Independent");
              expect(referenced).toBeDefined();
              expect(inline).toEqual(referenced);
              expect(independent).toBeDefined();
              expect(yield* workerAccessWithin(stack, "Open")).toBeUndefined();
              yield* refuseUnsupported();
              const resources = { ...stack.resources };
              delete resources["Directory/Team"];
              expect(
                yield* Effect.flip(workerAccessWithin({ ...stack, resources }, "Referenced")),
              ).toMatchObject({ message: expect.stringContaining("Group") });
              return { referenced, independent };
            }),
          { stage: "unit" },
        ).pipe(Effect.provide(accessTestServices)),
      );
    const first = await plan("example.com");
    expect(await plan("EXAMPLE.com")).toEqual(first);
    const second = await plan("new.example.com");
    expect(first.referenced?.digest).not.toBe(second.referenced?.digest);
    expect(first.independent?.digest).toBe(second.independent?.digest);
  });

  test("refuses a standalone Access Application even when named like an enrollment", async () => {
    expect(
      await sweep([
        worker({ access: { policies: [{ decision: "allow", include: ["everyone"] }] } }),
        {
          Type: "Cloudflare.Access.Application",
          id: "Api/Access",
          Props: { type: "self_hosted" },
        },
      ]),
    ).toContain("only dedicated Worker enrollments are supported");
  });

  test("stock Policy and Group providers reconcile identities without cloud credentials", async () => {
    const stage = "unit";
    const output = await Effect.runPromise(
      deploy({ stack: accessStack("example.com", false), stage }).pipe(
        Effect.provide(accessTestServices),
      ),
    );
    expect(output.team).toEqual({
      groupId: localAccessId({ name: "AccessFixture", stage }, "group", "Directory/Team"),
      name: "Team display name",
      accountId: "organism:synthetic-access",
      isDefault: undefined,
    });
    expect(output.policy).toEqual({
      policyId: localAccessId({ name: "AccessFixture", stage }, "policy", "Policy"),
      name: "AccessFixture-unit-Policy",
      decision: "allow",
      accountId: "organism:synthetic-access",
      createdAt: undefined,
      updatedAt: undefined,
    });
    expect(output.team.groupId).not.toBe(output.staff.groupId);
    const next = await Effect.runPromise(
      deploy({ stack: accessStack("new.example.com", false), stage }).pipe(
        Effect.provide(accessTestServices),
      ),
    );
    expect(next).toEqual(output);
  });

  test("the stack sweep reports an unsupported gate before staging or a name/ID lookup", async () => {
    expect(
      await sweep([
        worker({
          access: {
            policies: [{ decision: "allow", include: ["everyone"], exclude: [{ geo: "US" }] }],
          },
        }),
      ]),
    ).toContain("Worker Api: unsupported Access policies[0].exclude[0] 'geo'");
    expect(
      await sweep([
        worker({ access: { policies: ["Finance"] } }),
        {
          Type: "Cloudflare.Access.Policy",
          id: "Policy",
          Props: { name: "Finance", decision: "allow", include: ["everyone"] },
        },
      ]),
    ).toContain("unknown local Policy Finance");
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
      await sweep([worker({}), helperOf({})], {
        Api: [bindsTo(helper)],
      }),
    ).toBeUndefined();
    // A literal naming a Worker whose `name` pins it reaches it too.
    expect(
      await sweep([worker({}), helperOf({ name: "helper" })], {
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
      await sweep([worker({})], {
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

  test("refuses a service binding reading two Workers, naming both", async () => {
    const refusal = await sweep([worker({}), helperOf({}), workerOf("Other")], {
      Api: [
        {
          sid: "Both",
          data: {
            bindings: [
              {
                type: "service",
                name: "Both",
                service: Output.interpolate`${nameOf(helper)}-${nameOf(resource(workerOf("Other")))}`,
              },
            ],
          },
        },
      ],
    });
    expect(refusal).toContain(
      "Worker Api: service binding Both reads more than one Worker (Helper, Other)",
    );
    expect(refusal).not.toContain("no Worker in this stack");
  });

  test("orders the Workers a root reaches callees before callers, cutting a cycle", () => {
    const [b, c] = [resource(workerOf("B")), resource(workerOf("C"))];
    const stack = {
      resources: Object.fromEntries([api, b, c].map((r) => [r.FQN, r])),
      bindings: {
        Api: [bindsTo(b), bindsTo(c)],
        B: [bindsTo(c)],
        C: [bindsTo(api)],
      },
    };
    expect(reachedWorkersOf(stack, "Api")).toEqual(["C", "B", "Api"]);
  });

  describe("awaitNamedCallees", () => {
    const named = (id: string, Props: Record<string, unknown> = {}) =>
      resource(workerOf(id, { name: id.toLowerCase(), ...Props }));
    const byName = (service: unknown) => ({
      sid: "Named",
      data: { bindings: [{ type: "service", name: "NAMED", service }] },
    });
    const declare = (
      workers: ReturnType<typeof resource>[],
      bindings: Record<string, unknown[]>,
    ) => ({
      resources: Object.fromEntries(workers.map((r) => [r.FQN, r])),
      bindings,
    });
    const workerIdOf = (worker: object) =>
      new Output.PropExpr(Output.of(worker as any), "workerId") as Output.Output<string>;
    const upstreams = (rows: unknown) =>
      Object.values(Output.upstreamAny(rows)).map((upstream) => upstream.FQN);
    /**
     * The Workers `bindings` makes each root wait on, by FQN.
     */
    const waits = (bindings: Record<string, any[]>) =>
      Object.fromEntries(
        Object.entries(bindings).map(([fqn, rows]) => [
          fqn,
          upstreams(rows.at(-1).data[AWAITS_DATA]).sort(),
        ]),
      );

    test("makes a root wait on each Worker it reaches by a pinned name or workerId", () => {
      const [a, b, c] = [named("A"), named("B"), named("C")];
      const stack = declare([a, b, c], {
        A: [byName("b"), bindsTo(c)],
        B: [byName(new Output.PropExpr(Output.of(c as any), "workerId"))],
      });
      const { bindings, refusal } = awaitNamedCallees(stack);
      expect(refusal).toBeUndefined();
      // It waits on C by its own binding already.
      expect(waits(bindings)).toEqual({ A: ["B"] });
      // The bindings keep their targets, and the result has nothing to change.
      expect(bindings.A!.map((row) => row.data!.bindings)).toEqual(
        stack.bindings.A!.map((row: any) => row.data.bindings),
      );
      const again = awaitNamedCallees({ ...stack, bindings: { ...stack.bindings, ...bindings } });
      expect(again).toEqual({ bindings: {}, refusal: undefined });
    });

    for (const [what, derive] of [
      ["mapped", (id: Output.Output<string>) => Output.map(id, (name) => `${name}`)],
      ["interpolated", (id: Output.Output<string>) => Output.interpolate`${id}`],
    ] as const) {
      test(`makes a root wait on a callee it binds by its ${what} workerId`, () => {
        const [a, b] = [named("A"), named("B")];
        const service = derive(workerIdOf(b));
        const { bindings, refusal } = awaitNamedCallees(declare([a, b], { A: [byName(service)] }));
        expect(refusal).toBeUndefined();
        expect(waits(bindings)).toEqual({ A: ["B"] });
      });
    }

    test("makes a root wait on a callee it binds by its ref's workerId", () => {
      const [a, b] = [named("A"), named("B")];
      const ref = new Output.RefExpr<any>(undefined, undefined, "B", { Type: b.Type });
      // As the plan binds a ref to a Worker the stack declares.
      Output.bindRef(ref, b as any);
      const { bindings, refusal } = awaitNamedCallees(
        declare([a, b], { A: [byName(new Output.PropExpr(ref, "workerId"))] }),
      );
      expect(refusal).toBeUndefined();
      expect(waits(bindings)).toEqual({ A: ["B"] });
    });

    test("adds nothing for an expression that waits on the callee's workerName", () => {
      const [a, b] = [named("A"), named("B")];
      for (const service of [
        nameOf(b),
        Output.map(nameOf(b), (name) => `${name}`),
        Output.interpolate`${nameOf(b)}`,
      ]) {
        expect(awaitNamedCallees(declare([a, b], { A: [byName(service)] })).bindings).toEqual({});
      }
    });

    describe("two callees binding each other by name", () => {
      const [greeter, mid] = [named("Greeter"), named("Mid")];
      const [root, web] = [named("Root"), named("Web")];
      const literal = (worker: { FQN: string }) => worker.FQN.toLowerCase();
      for (const [order, callees] of [
        ["Greeter declared first", [greeter, mid]],
        ["Mid declared first", [mid, greeter]],
      ] as const) {
        for (const [what, nameBy, roots] of [
          ["literals", literal, { Root: [bindsTo(mid)], Web: [bindsTo(greeter)] }],
          ["workerIds", workerIdOf, { Root: [bindsTo(mid)] }],
          ["literals, a root too", literal, { Root: [byName(literal(mid))] }],
        ] as [string, (worker: { FQN: string }) => unknown, Record<string, unknown[]>][]) {
          test(`deploys both before every root: ${what}, ${order}`, async () => {
            const stack = declare([...callees, root, ...("Web" in roots ? [web] : [])], {
              Greeter: [byName(nameBy(mid))],
              Mid: [byName(nameBy(greeter))],
              ...roots,
            });
            const { bindings, refusal } = awaitNamedCallees(stack);
            expect(refusal).toBeUndefined();
            const ordered = { ...stack, bindings: { ...stack.bindings, ...bindings } };
            for (const fqn of Object.keys(roots)) {
              expect(componentOf(ordered, fqn)).toEqual(componentOf(stack, fqn));
              expect(upstreams(ordered.bindings[fqn]).sort()).toEqual(["Greeter", "Mid"]);
            }
            expect(awaitNamedCallees(ordered)).toEqual({ bindings: {}, refusal: undefined });
            // The extra wait is no binding data an Organism refuses.
            const declared = [...callees, root, web].map(({ FQN: id, ...rest }) => ({
              id,
              ...rest,
            }));
            expect(await sweep(declared, ordered.bindings)).toBeUndefined();
          });
        }
      }

      test("makes a root wait on one that waits on another root", () => {
        const late = named("Greeter", { tags: [nameOf(web)] });
        const { bindings, refusal } = awaitNamedCallees(
          declare([mid, late, root, web], {
            Root: [bindsTo(mid), byName("greeter")],
            Web: [bindsTo(mid)],
          }),
        );
        expect(refusal).toBeUndefined();
        expect(waits(bindings)).toEqual({ Root: ["Greeter"] });
      });

      test("is still refused when the one left waits on a root", () => {
        for (const waitedOn of [root, web]) {
          const late = named("Greeter", { tags: [nameOf(waitedOn)] });
          const { refusal } = awaitNamedCallees(
            declare([mid, late, root, web], {
              Greeter: [byName("mid")],
              Mid: [byName("greeter")],
              Root: [bindsTo(mid)],
              Web: [bindsTo(mid)],
            }),
          );
          expect(refusal).toContain(
            `Worker Mid binds Worker Greeter by its name (service binding NAMED), and Worker Greeter waits on an output of Worker ${waitedOn.FQN}`,
          );
        }
      });
    });

    const kv = (id: string, title: unknown) =>
      resource({ Type: "Cloudflare.KV.Namespace", id, Props: { title } });
    const idOf = (namespace: object) =>
      new Output.PropExpr(Output.of(namespace as any), "namespaceId");
    const bindsKv = (namespace: object) => ({
      sid: "Titles",
      data: { bindings: [{ type: "kv_namespace", name: "TITLES", namespaceId: idOf(namespace) }] },
    });

    describe("a callee the root also reaches through a KV namespace", () => {
      const a = named("A");
      const titles = kv("Titles", nameOf(a));
      for (const [how, service] of [
        ["its name", "a"],
        ["its workerId", workerIdOf(a)],
      ] as const) {
        for (const [what, workers, bindings] of [
          ["the root binds", [named("Root")], { Root: [byName(service), bindsKv(titles)] }],
          [
            "the root reads in its props",
            [named("Root", { tags: [idOf(titles)] })],
            { Root: [byName(service)] },
          ],
          [
            "a callee in between binds",
            [named("Root"), named("Mid")],
            { Root: [bindsTo(named("Mid"))], Mid: [byName(service), bindsKv(titles)] },
          ],
        ] as [string, ReturnType<typeof resource>[], Record<string, unknown[]>][]) {
          test(`makes the root wait on it: bound by ${how}, a namespace ${what}`, () => {
            const stack = declare([a, titles, ...workers], bindings);
            const { bindings: rows, refusal } = awaitNamedCallees(stack);
            expect(refusal).toBeUndefined();
            expect(waits(rows)).toEqual({ Root: ["A"] });
          });
        }
      }
    });

    test("refuses two roots whose waits would form a cycle, naming who waits on whom", () => {
      const [api, web, other] = [named("Api"), named("Web"), named("Other")];
      const greeter = named("Greeter", { tags: [nameOf(web)] });
      const mid = named("Mid", { tags: [nameOf(api)] });
      const apiFirst =
        "Worker Api binds Worker Greeter by its name (service binding NAMED), and Worker Greeter waits on an output of Worker Web, which waits on Worker Mid, which waits on Worker Api, so their App would be Committed before a change to Worker Greeter; remove one of those dependencies";
      const webFirst =
        "Worker Web binds Worker Mid by its name (service binding NAMED), and Worker Mid waits on an output of Worker Api, which waits on Worker Greeter, which waits on Worker Web, so their App would be Committed before a change to Worker Mid; remove one of those dependencies";
      // A literal is no reference, so only the wait Api got first closes the cycle.
      for (const [greeterName, midName, expected] of [
        ["greeter", "mid", webFirst],
        [workerIdOf(greeter), workerIdOf(mid), apiFirst],
      ]) {
        for (const workers of permutationsOf([api, web, other, greeter, mid])) {
          const stack = declare(workers, {
            Api: [byName(greeterName), bindsTo(other)],
            Web: [byName(midName), bindsTo(other)],
          });
          const { bindings, refusal } = awaitNamedCallees(stack);
          expect(bindings).toEqual({});
          expect(refusal).toBe(expected as string);
        }
      }
    });

    // Every small stack of up to two roots (R, S), two callees (A, B) and a
    // KV namespace (K), under every order of declaration.
    describe("over generated stacks", () => {
      type Form = "literal" | "workerId" | "workerName";
      type Service = { from: string; to: string; form: Form };
      /** A value one resource holds: `from` reads an output of `to`. */
      type Read = { from: string; to: string; form: "workerId" | "workerName" | "namespaceId" };
      type Shape = { services: Service[]; tags: Read[]; title?: string; binds?: string };
      const service = (from: string, to: string, ...forms: Form[]): Service[][] =>
        forms.map((form) => [{ from, to, form }]);
      const read = (from: string, to: string, form: Read["form"] = "workerName"): Read[] => [
        { from, to, form },
      ];
      const shapes: Shape[] = [];
      for (const root of service("R", "A", "literal", "workerId", "workerName"))
        for (const second of [
          [],
          ...service("S", "B", "literal", "workerId"),
          ...service("S", "A", "literal", "workerId", "workerName"),
        ])
          for (const inner of [[], ...service("A", "B", "literal", "workerName")])
            for (const back of [[], ...service("B", "A", "workerId")])
              for (const aTags of [
                [],
                read("A", "R"),
                read("A", "S"),
                read("A", "R", "workerId"),
                read("A", "S", "workerId"),
              ])
                for (const bTags of [
                  [],
                  read("B", "R"),
                  read("B", "S"),
                  read("B", "S", "workerId"),
                  read("B", "K", "namespaceId"),
                ])
                  for (const between of [
                    {},
                    { title: "A", binds: "B" },
                    { title: "A", binds: "S" },
                    { title: "A", tags: read("R", "K", "namespaceId") },
                    { title: "R" },
                  ] as { title?: string; binds?: string; tags?: Read[] }[]) {
                    const services = [...root, ...second, ...inner, ...back];
                    const tags = [...aTags, ...bTags, ...(between.tags ?? [])];
                    const has = (id: string) =>
                      id === "K"
                        ? between.title !== undefined
                        : id === "R" || services.some(({ from, to }) => from === id || to === id);
                    const ends = [...services, ...tags].flatMap(({ from, to }) => [from, to]);
                    if ([...ends, between.binds ?? "R"].every(has)) {
                      shapes.push({ services, tags, title: between.title, binds: between.binds });
                    }
                  }

      const idsOf = ({ services, title }: Shape) => [
        ...new Set(services.flatMap(({ from, to }) => [from, to])),
        ...(title === undefined ? [] : ["K"]),
      ];
      const reachedFrom = (edges: { from: string; to: string }[], from: string) => {
        const seen = new Set<string>();
        const next = [from];
        for (const id of next) {
          for (const edge of edges) {
            if (edge.from === id && !seen.has(edge.to)) {
              seen.add(edge.to);
              next.push(edge.to);
            }
          }
        }
        return seen;
      };

      const build = (shape: Shape, order: string[]) => {
        // Outputs read their resource's type and FQN, so the props that hold
        // them are filled in once every resource exists.
        const byId = Object.fromEntries(
          order.map((id) => [id, id === "K" ? kv(id, undefined) : named(id, { tags: [] })]),
        ) as Record<string, { FQN: string; Props: Record<string, any> }>;
        const output = (id: string, form: string) =>
          new Output.PropExpr(Output.of(byId[id] as any), form as never);
        for (const { from, to, form } of shape.tags) byId[from]!.Props.tags.push(output(to, form));
        if (shape.title !== undefined) byId.K!.Props.title = output(shape.title, "workerName");
        const bindings: Record<string, unknown[]> = {};
        for (const { from, to, form } of shape.services) {
          (bindings[from] ??= []).push({
            sid: to,
            data: {
              bindings: [
                {
                  type: "service",
                  name: to,
                  service: form === "literal" ? to.toLowerCase() : output(to, form),
                },
              ],
            },
          });
        }
        if (shape.binds !== undefined) (bindings[shape.binds] ??= []).push(bindsKv(byId.K!));
        return declare(order.map((id) => byId[id]) as never, bindings);
      };

      test("makes the roots stage last of all, without a cycle, or refuses what can't", () => {
        type Edge = { from: string; to: string };
        const wrong = new Map<string, Shape>();
        let [refused, shared] = [0, 0];
        for (const shape of shapes) {
          const { services, tags, title, binds } = shape;
          const roots = ["R", "S", "B"].filter(
            (id) =>
              services.some(({ from }) => from === id) && services.every(({ to }) => to !== id),
          );
          const namespace = [
            ...(title === undefined ? [] : [{ from: "K", to: title }]),
            ...(binds === undefined ? [] : [{ from: binds, to: "K" }]),
          ];
          // What a change reaches: a Worker's id stays the same, as does the
          // id of a namespace.
          const changesWith = [...services, ...tags].filter(({ form }) => form === "workerName");
          // What must finish first, as when it is created: only a Worker's
          // id is there before it.
          const waitsFor = [
            ...[...services, ...tags].filter(({ form }) => /workerName|namespaceId/.test(form)),
            ...namespace,
          ];
          // A literal is no reference: Alchemy doesn't see it.
          const refers = [
            ...services.filter(({ form }) => form !== "literal"),
            ...tags,
            ...namespace,
          ];
          const component = (root: string) => {
            const joined = (from: string) => reachedFrom(services, from);
            return roots.filter(
              (other) => other === root || [...joined(other)].some((id) => joined(root).has(id)),
            );
          };
          // Whether the App is Committed only once each Worker's change has
          // staged, with the waits `added`. The roots of an App meet before
          // one Commits it, so one root's wait is enough for a Worker, unless
          // that Worker in turn waits for a root which that wait holds up.
          const deploys = (added: Edge[]) =>
            added.every(({ from, to }) => !reachedFrom([...refers, ...added], to).has(from)) &&
            roots.every((root) =>
              [...reachedFrom(services, root)].every((callee) => {
                const awaits = (id: string) =>
                  reachedFrom([...changesWith, ...added], id).has(callee);
                return (
                  awaits(root) ||
                  (component(root).some(awaits) &&
                    !reachedFrom([...waitsFor, ...added], callee).has(root))
                );
              }),
            );
          const possible = roots.flatMap((from) =>
            [...reachedFrom(services, from)].map((to) => ({ from, to })),
          );
          const deployable = Array.from({ length: 2 ** possible.length }, (_, chosen) =>
            possible.filter((_, index) => chosen & (1 << index)),
          ).some(deploys);
          for (const order of permutationsOf(idsOf(shape))) {
            const { bindings, refusal } = awaitNamedCallees(build(shape, order));
            const added = Object.entries(waits(bindings as never)).flatMap(([from, on]) =>
              on.map((to) => ({ from, to })),
            );
            const report = (what: string) => wrong.set(what, wrong.get(what) ?? shape);
            if (refusal !== undefined) {
              refused += 1;
              if (deployable) report("a needless refusal");
            } else if (!deploys(added)) {
              report("a Commit without a Worker's change, or a deploy that never ends");
            } else if (
              possible.some(
                ({ from, to }) => !reachedFrom([...changesWith, ...added], from).has(to),
              )
            ) {
              shared += 1;
            }
          }
        }
        expect(Object.fromEntries(wrong)).toEqual({});
        expect(refused).toBeGreaterThan(0);
        expect(shared).toBeGreaterThan(0);
      }, 120_000);
    });

    describe("a callee another root of the App waits on", () => {
      const [api, web] = [named("Api"), named("Web")];
      /** Greeter reading `output` of Web, and Api waiting on Greeter. */
      const shop = (output: unknown, web: ReturnType<typeof resource>, rows: unknown[]) => {
        const greeter = named("Greeter", { tags: [output] });
        return {
          greeter,
          stack: declare([web, greeter, api], { Api: [bindsTo(greeter)], Web: rows }),
        };
      };

      for (const [how, service] of [
        ["its workerId", workerIdOf(named("Greeter"))],
        ["a literal", "greeter"],
      ] as const) {
        test(`needs no wait of the root it reads the workerId of, which binds it by ${how}`, () => {
          const { stack } = shop(workerIdOf(web), web, [byName(service)]);
          expect(awaitNamedCallees(stack)).toEqual({ bindings: {}, refusal: undefined });
        });
      }

      test("needs no wait of a root bound to a namespace titled by its workerName", () => {
        const greeter = named("Greeter", { tags: [workerIdOf(web)] });
        const titles = kv("Titles", nameOf(greeter));
        const stack = declare([web, greeter, titles, api], {
          Api: [bindsTo(greeter)],
          Web: [byName("greeter"), bindsKv(titles)],
        });
        expect(awaitNamedCallees(stack)).toEqual({ bindings: {}, refusal: undefined });
      });

      test("is refused when it waits on the root, directly or through a namespace", () => {
        const refusal = "Worker Web binds Worker Greeter by its name (service binding NAMED)";
        const { stack } = shop(nameOf(web), web, [byName("greeter")]);
        expect(awaitNamedCallees(stack).refusal).toContain(refusal);
        const titles = kv("Titles", nameOf(web));
        const through = shop(idOf(titles), web, [byName("greeter")]).stack;
        expect(
          awaitNamedCallees({ ...through, resources: { ...through.resources, Titles: titles } })
            .refusal,
        ).toContain(refusal);
      });

      test("doesn't spare the Worker that binds it by its workerId, which would close a cycle", () => {
        const greeter = named("Greeter", { tags: [workerIdOf(web)] });
        const mid = named("Mid");
        for (const workers of permutationsOf([api, web, greeter, mid])) {
          const { bindings, refusal } = awaitNamedCallees(
            declare(workers, {
              Api: [byName("greeter")],
              Web: [byName("mid")],
              Mid: [byName(workerIdOf(greeter))],
            }),
          );
          expect(bindings).toEqual({});
          expect(refusal).toContain(
            "Worker Web binds Worker Mid by its name (service binding NAMED), and Worker Mid waits on an output of Worker Greeter, which waits on Worker Web",
          );
        }
      });

      test("is refused when no root can wait on every callee", () => {
        const greeter = named("Greeter", { tags: [workerIdOf(web)] });
        const mailer = named("Mailer", { tags: [workerIdOf(api)] });
        const both = [byName("greeter"), byName("mailer")];
        for (const workers of permutationsOf([api, web, greeter, mailer])) {
          const { bindings, refusal } = awaitNamedCallees(
            declare(workers, { Api: both, Web: both }),
          );
          expect(bindings).toEqual({});
          expect(refusal).toContain("by its name (service binding NAMED)");
        }
      });
    });

    test("refuses a callee that waits on the root binding it by name", () => {
      const root = named("Root");
      const { bindings, refusal } = awaitNamedCallees(
        declare([root, named("A", { tags: [nameOf(root)] })], { Root: [byName("a")] }),
      );
      expect(bindings).toEqual({});
      expect(refusal).toContain(
        "Worker Root binds Worker A by its name (service binding NAMED), and Worker A waits on an output of Worker Root",
      );
      expect(refusal).toEndWith("; remove that dependency");
      expect(refusal).not.toContain("workerName");
    });

    test("refuses a callee that waits on the root binding it by its workerId", () => {
      const root = named("Root");
      const a = named("A", { tags: [nameOf(root)] });
      for (const service of [
        workerIdOf(a),
        Output.map(workerIdOf(a), (name) => `${name}`),
        Output.interpolate`${workerIdOf(a)}`,
      ]) {
        const { bindings, refusal } = awaitNamedCallees(
          declare([root, a], { Root: [byName(service)] }),
        );
        expect(bindings).toEqual({});
        expect(refusal).toContain("Worker Root binds Worker A by its name (service binding NAMED)");
      }
    });

    test("refuses it too when the root reads the callee's workerId elsewhere", () => {
      const root: ReturnType<typeof resource> = named("Root", { env: {} });
      const a = named("A", { tags: [nameOf(root)] });
      root.Props.env = { NAME: workerIdOf(a) };
      const { refusal } = awaitNamedCallees(declare([root, a], { Root: [byName("a")] }));
      expect(refusal).toContain("Worker Root binds Worker A by its name (service binding NAMED)");
    });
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
        primary: "Api",
        deploys: true,
      });
    });

    test("joins a caller and its callees, named and Committed by the single root", () => {
      const stack = declare([workerOf("Api"), workerOf("B"), workerOf("C")], {
        Api: [bindsTo(b)],
        B: [bindsTo(c)],
      });
      const expected = {
        workers: ["C", "B", "Api"],
        roots: ["Api"],
        primary: "Api",
        deploys: true,
      };
      // Every member finds the same component.
      expect(componentOf(stack, "Api")).toEqual(expected);
      expect(componentOf(stack, "C")).toEqual(expected);
    });

    test("names two roots sharing a callee after the first by logical ID, both Committing", () => {
      const stack = declare([workerOf("D"), workerOf("Api"), workerOf("C")], {
        D: [bindsTo(c)],
        Api: [bindsTo(c)],
      });
      expect(componentOf(stack, "C")).toEqual({
        workers: ["C", "Api", "D"],
        roots: ["Api", "D"],
        primary: "Api",
        deploys: true,
      });
    });

    test("deploys nothing when a cycle hangs off the roots' reach", () => {
      // Api binds C; D and B bind each other, and D binds C: no root reaches
      // D or B.
      const stack = declare([workerOf("Api"), workerOf("B"), workerOf("C"), workerOf("D")], {
        Api: [bindsTo(c)],
        B: [bindsTo(d)],
        D: [bindsTo(b), bindsTo(c)],
      });
      expect(componentOf(stack, "C")).toMatchObject({ roots: ["Api"], deploys: false });
    });

    test("has no primary Worker for a cycle with no root", () => {
      const stack = declare([workerOf("C"), workerOf("D")], { C: [bindsTo(d)], D: [bindsTo(c)] });
      expect(componentOf(stack, "C")).toMatchObject({
        roots: [],
        primary: undefined,
        deploys: false,
      });
    });
  });

  describe("for Workers joined by service bindings", () => {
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

    test("refuses a storage warning limit that isn't a positive whole number", async () => {
      for (const storageWarnAtMb of [0, 1.5, -1]) {
        expect(await sweep([worker({ organism: { storageWarnAtMb } })])).toContain(
          "`organism.storageWarnAtMb` must be a whole number of MB greater than 0",
        );
      }
      expect(await sweep([worker({ organism: { storageWarnAtMb: 1 } })])).toBeUndefined();
    });

    test("refuses an `organism` key it doesn't know or tags it can't apply", async () => {
      expect(await sweep([worker({ organism: { memoryMB: 512 } })])).toContain(
        "Worker Api: `organism.memoryMB` is not a setting; use memoryMb, nodeEnv, outbound, protect, recordRequests, storageWarnAtMb or tailscale",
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

    test("refuses App tags that two Workers or the primary Worker contradict", async () => {
      const tailscale = (settings: Record<string, unknown>) => ({
        organism: { tailscale: settings },
      });
      const joined = { Api: [bindsTo(helper)] };
      const api = worker(tailscale({ tags: ["tag:api"] }));
      expect(
        await sweep(
          [worker(tailscale({ appTags: ["tag:a"] })), helperOf(tailscale({ appTags: ["tag:b"] }))],
          joined,
        ),
      ).toContain("Workers Helper and Api set `organism.tailscale.appTags`");
      const conflict = "but Api, the App's primary Worker, sets `organism.tailscale.tags`";
      const app = helperOf(tailscale({ appTags: ["tag:app"], tags: ["tag:helper"] }));
      expect(await sweep([api, app], joined)).toContain(conflict);
      // A callee's own tags are its Service's, and a value waiting on another
      // resource is checked once it is known.
      expect(await sweep([worker({}), app], joined)).toBeUndefined();
      for (const appTags of [pending, [pending, "tag:app"]]) {
        expect(await sweep([api, helperOf(tailscale({ appTags }))], joined)).toBeUndefined();
      }
      // The recorded primary Worker stays it while it is a member.
      const recorded = {
        Helper: {
          resourceType: "Cloudflare.Worker",
          fqn: "Helper",
          logicalId: "Helper",
          instanceId: "helper-instance",
          providerVersion: 0,
          status: "created",
          downstream: [],
          bindings: [],
          props: {},
          attr: { workerName: "helper", organism: { app: "helper", primary: true } },
        },
      };
      expect(await sweep([api, app], joined, recorded)).toContain(
        "but Helper, the App's primary Worker",
      );
    });

    test("refuses App tags that aren't tags, without needing a Service", async () => {
      const tagged = (appTags: unknown) =>
        worker({ workersDev: false, organism: { tailscale: { appTags } } });
      expect(await sweep([tagged(["shop"])])).toContain(
        'Worker Api: `organism.tailscale.appTags`: "shop" is not a tag; use the form tag:name',
      );
      expect(await sweep([tagged([])])).toContain("must name at least one tag");
      expect(await sweep([tagged(["tag:shop"])])).toBeUndefined();
    });

    test("refuses tailnet destinations that are malformed or that two Workers of an App disagree on", async () => {
      const db = { machine: "db", ports: [5432] };
      expect(await sweep([worker({ organism: { outbound: [{ machine: "db" }] } })])).toContain(
        "Worker Api: `organism.outbound[0]`: a `machine` needs at least one TCP port",
      );
      expect(
        await sweep(
          [
            worker({ organism: { outbound: [db] } }),
            helperOf({ organism: { outbound: [{ worker: "reports" }] } }),
          ],
          { Api: [bindsTo(helper)] },
        ),
      ).toContain("organism.outbound");
      expect(
        await sweep(
          [worker({ organism: { outbound: [db] } }), helperOf({ organism: { outbound: [db] } })],
          { Api: [bindsTo(helper)] },
        ),
      ).toBeUndefined();
      // A name waiting on another resource is checked once it is known.
      expect(
        await sweep(
          [
            worker({ organism: { outbound: [{ worker: pending }] } }),
            helperOf({ organism: { outbound: [{ worker: "reports" }] } }),
          ],
          { Api: [bindsTo(helper)] },
        ),
      ).toBeUndefined();
      expect(
        await sweep([worker({ organism: { outbound: [{ worker: pending }] } })]),
      ).toBeUndefined();
    });

    test("refuses the removed `organism.placementWeight` setting even when undefined", async () => {
      for (const placementWeight of [2, undefined]) {
        expect(await sweep([worker({ organism: { placementWeight } })])).toContain(
          "Worker Api: `organism.placementWeight` is not a setting; use memoryMb, nodeEnv, outbound, protect, recordRequests, storageWarnAtMb or tailscale",
        );
      }
    });

    test("refuses `organism` on a Worker no root reaches, whose App isn't deployed", async () => {
      expect(
        await sweep([worker({ organism: { memoryMb: 512 } }), helperOf({})], {
          Api: [bindsTo(helper)],
          Helper: [bindsTo(api)],
        }),
      ).toContain(
        "Worker Api: `organism` is supported only on a Worker whose App organism deploys, but service bindings join this one to Workers no root reaches",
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
      ).toContain("Worker Helper: name `organism-router` is reserved for the App's router");
      expect(await sweep([worker({ name: "organism-router" })])).toContain(
        "Worker Api: name `organism-router` is reserved for the App's router",
      );
    });
  });

  test("allows crons on any Worker of an App with more than one, which its router fires", async () => {
    const cases: [Record<string, unknown>, Record<string, unknown>, Record<string, unknown[]>][] = [
      [{}, { crons: ["* * * * *"] }, {}],
      [{}, {}, { Helper: [{ sid: "Cron", data: { crons: ["* * * * *"] } }] }],
      [{ crons: ["* * * * *"] }, { crons: ["* * * * *"] }, {}],
    ];
    for (const [apiProps, props, binds] of cases) {
      expect(
        await sweep([worker(apiProps), helperOf(props)], {
          Api: [bindsTo(helper)],
          ...binds,
        }),
      ).toBeUndefined();
    }
  });

  test("allows a user's export and service binding named __OrganismScheduled", async () => {
    expect(await sweep([worker({ exports: { __OrganismScheduled: {} } })])).toBeUndefined();
    expect(
      await sweep([worker({}), helperOf({})], {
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
    ).toBeUndefined();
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
    const refusal = await sweep([worker({}), helperOf({})], {
      Api: [counter(nameOf(helper))],
      Helper: [counter()],
    });
    expect(refusal).toContain(
      "Worker Api: Durable Object binding Counter reaches class Counter on another Worker (Helper)",
    );
    expect(refusal).toContain(
      "expose RPC methods on Helper that use it and call them through `bindWorker`",
    );
    expect(
      await sweep([worker({}), helperOf({ name: "helper" })], {
        Api: [counter("helper")],
      }),
    ).toContain("Durable Object binding Counter reaches class Counter on another Worker (Helper)");
  });

  test("allows a Durable Object bound through its own Worker", async () => {
    expect(await sweep([worker({})], { Api: [counter(nameOf(api)), counter()] })).toBeUndefined();
  });

  test("refuses two of an App's Workers hosting one Durable Object class", async () => {
    const binds = {
      Api: [counter(), bindsTo(helper)],
      Helper: [counter(nameOf(helper))],
    };
    const refusal = await sweep([worker({}), helperOf({})], binds);
    expect(refusal).toContain(
      "App of Worker Api: Workers Helper and Api both host Durable Object class Counter",
    );
    expect(refusal).toContain("call them through `bindWorker`");
  });

  test("refuses a Durable Object class hosted by a Worker two hops from the root", async () => {
    const [b, c] = [resource(workerOf("B")), resource(workerOf("C"))];
    const refusal = await sweep([worker({}), workerOf("B"), workerOf("C")], {
      Api: [counter(), bindsTo(b)],
      B: [bindsTo(c)],
      C: [counter()],
    });
    expect(refusal).toContain(
      "App of Worker Api: Workers C and Api both host Durable Object class Counter",
    );
  });

  test("allows two Apps' Workers hosting one Durable Object class", async () => {
    expect(
      await sweep([worker({}), helperOf({})], {
        Api: [counter()],
        Helper: [counter()],
      }),
    ).toBeUndefined();
  });

  test("allows crons on a Worker alone", async () => {
    expect(await sweep([worker({ crons: ["* * * * *"] })])).toBeUndefined();
  });

  test("allows Consumers of a Worker alone, by its `workerName` or pinned name", async () => {
    expect(
      await sweep([worker({}), consumer("Jobs1", { scriptName: nameOf(api) })]),
    ).toBeUndefined();
    expect(
      await sweep([worker({ name: "shop" }), consumer("Jobs1", { scriptName: "shop" })]),
    ).toBeUndefined();
  });

  test("refuses Consumers naming no Worker, or one no root reaches", async () => {
    expect(await sweep([worker({}), consumer("Jobs1", { scriptName: "elsewhere" })])).toContain(
      "Queue Consumer Jobs1: `scriptName` must be the `workerName` of a Worker in this stack",
    );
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
        consumer("Jobs1", { scriptName: nameOf(api) }),
        consumer("Jobs2", { scriptName: nameOf(helper) }),
      ]),
    ).toContain("Queue Consumers Jobs1 and Jobs2 consume the same queue");
  });

  const sendsTo = (queue: unknown) => ({
    sid: "Jobs",
    data: { bindings: [{ type: "queue", name: "JOBS", queueName: queue }] },
  });
  const jobsName = new Output.PropExpr(Output.of(jobs as any), "queueName");
  const queueOf = (id: string, Props: Record<string, unknown> = {}): Declared => ({
    Type: "Cloudflare.Queues.Queue",
    id,
    Props,
  });

  test("refuses a Consumer whose queue a Worker of another App sends to", async () => {
    const declared = [
      worker({}),
      helperOf({}),
      queueOf("Jobs"),
      consumer("Jobs1", { scriptName: nameOf(helper) }),
    ];
    const refusal =
      "Queue Consumer Jobs1: Worker Api sends to its queue, but it and the consuming Worker Helper are separate Apps";
    expect(await sweep(declared, { Api: [sendsTo(jobsName)] })).toContain(refusal);
    // Also when the consuming App sends to it as well.
    expect(
      await sweep(declared, { Helper: [sendsTo(jobsName)], Api: [sendsTo(jobsName)] }),
    ).toContain(refusal);
    // A service binding either way makes them one App.
    expect(await sweep(declared, { Api: [sendsTo(jobsName), bindsTo(helper)] })).toBeUndefined();
    expect(
      await sweep(declared, { Api: [sendsTo(jobsName)], Helper: [bindsTo(api)] }),
    ).toBeUndefined();
  });

  test("matches a queue named by a literal with its Queue's pinned name", async () => {
    const pinned = queueOf("Jobs", { name: "jobs" });
    const byResource = {
      queueId: new Output.PropExpr(Output.of(resource(pinned) as any), "queueId"),
      scriptName: nameOf(helper),
    };
    expect(
      await sweep([worker({}), helperOf({}), pinned, consumer("Jobs1", byResource)], {
        Api: [sendsTo("jobs")],
      }),
    ).toContain("Queue Consumer Jobs1: Worker Api sends to its queue");
    expect(
      await sweep([
        worker({}),
        pinned,
        consumer("Jobs1", { ...byResource, scriptName: nameOf(api) }),
        consumer("Jobs2", { queueId: "jobs", scriptName: nameOf(api) }),
      ]),
    ).toContain("Queue Consumers Jobs1 and Jobs2 consume the same queue");
    expect(
      await sweep([worker({}), helperOf({}), pinned, consumer("Jobs1", byResource)], {
        Api: [sendsTo("other")],
      }),
    ).toBeUndefined();
  });

  test("refuses a dead-letter queue consumed in another App", async () => {
    const dlq = resource(queueOf("Dlq"));
    const declared = [
      worker({}),
      helperOf({}),
      queueOf("Jobs"),
      queueOf("Dlq"),
      consumer("Jobs1", {
        scriptName: nameOf(api),
        deadLetterQueue: new Output.PropExpr(Output.of(dlq as any), "queueName"),
      }),
      consumer("Dead", {
        queueId: new Output.PropExpr(Output.of(dlq as any), "queueId"),
        scriptName: nameOf(helper),
      }),
    ];
    expect(await sweep(declared, { Api: [sendsTo(jobsName)] })).toContain(
      "Queue Consumer Dead: Worker Api dead-letters into its queue (Queue Consumer Jobs1), but it and the consuming Worker Helper are separate Apps",
    );
    expect(await sweep(declared, { Api: [sendsTo(jobsName), bindsTo(helper)] })).toBeUndefined();
  });
});

describe("refuseUnsupported for Containers", () => {
  test("refuses a Container even when its image is unresolved", async () => {
    const box = { Type: "Cloudflare.Container", id: "Box", Props: { image: pending } };
    expect(await sweep([box])).toContain("Container Box: Containers are not supported");
  });

  test("refuses Container binding rows even before their hash resolves", async () => {
    expect(
      await sweep([worker({})], {
        Api: [{ sid: "Box", data: { containers: [{ className: "Box", hash: pending }] } }],
      }),
    ).toContain("Containers are not supported");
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

describe("refuseUnsupported for a Worker's service tags", () => {
  const tagged = (tags: unknown) => worker({ organism: { tailscale: { tags } } });

  test("allows tags and no tags", async () => {
    expect(await sweep([worker({ organism: { tailscale: {} } })])).toBeUndefined();
    expect(await sweep([tagged(["tag:shop", "tag:web-1"])])).toBeUndefined();
  });

  test("refuses a value that isn't a tag, naming it", async () => {
    for (const tag of ["shop", "tag:", "tag:1shop", "tag:a_b", "TAG:shop"]) {
      expect(await sweep([tagged(["tag:ok", tag])])).toContain(
        `Worker Api: \`organism.tailscale.tags\`: ${JSON.stringify(tag)} is not a tag`,
      );
    }
    expect(await sweep([tagged([])])).toContain(
      "`organism.tailscale.tags` must name at least one tag",
    );
  });

  test("checks tags from an expression, and skips one waiting on another resource", async () => {
    expect(await sweep([tagged([pending, "shop"])])).toContain('"shop" is not a tag');
    expect(await sweep([tagged(pending)])).toBeUndefined();
    expect(
      await sweep([tagged([Output.literal("tag:a").pipe(Output.map(() => "bad"))])]),
    ).toContain('"bad" is not a tag');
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

  test("refuses a domain on a Worker no root reaches, whose App isn't deployed", async () => {
    const api = resource(worker({ domain: "shop.example.test" }));
    const helper = resource({ Type: "Cloudflare.Worker", id: "Helper", Props: { main: "./h.ts" } });
    const binds = (target: object, name: string) => ({
      sid: name,
      data: {
        bindings: [
          {
            type: "service",
            name,
            service: new Output.PropExpr(Output.of(target as any), "workerName"),
          },
        ],
      },
    });
    expect(
      await sweep(
        [
          worker({ domain: "shop.example.test" }),
          { Type: "Cloudflare.Worker", id: "Helper", Props: { main: "./h.ts" } },
        ],
        { Api: [binds(helper, "Helper")], Helper: [binds(api, "Api")] },
      ),
    ).toContain("Worker Api: `domain` is supported only on a Worker whose App organism deploys");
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
        ...deployed("Api", { app: "api", primary: true, commits: true }),
        ...deployed("Mail", { app: "mail", primary: true, commits: true }),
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
          { app: "api", primary: true, commits: true, members: ["Greeter", "Api"] },
          { GREETER: "Greeter" },
        ),
        ...deployed("Greeter", { app: undefined, primary: false, commits: false }),
        ...deployed("Mail", { app: "mail", primary: true, commits: true }),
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
          { app: "api", primary: true, commits: true, members: ["Greeter", "Api"] },
          { GREETER: "Greeter" },
        ),
        ...deployed("Greeter", { app: "api", primary: false, commits: false }),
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
          { app: "front", primary: true, commits: true, members: ["Api", "Greeter", "Front"] },
          { API: "Api", GREETER: "Greeter" },
        ),
        ...deployed("Api", { app: "front", primary: false, commits: false }),
        ...deployed("Greeter", { app: "front", primary: false, commits: false }),
      },
    );
    expect(refusal).toContain("App front");
    expect(refusal).toContain("Workers Api and Greeter");
    expect(refusal).toContain("removing Worker Front");
  });

  test("allows removing a leaf or the primary Worker, and a new Worker joining a deployed App", async () => {
    const front = deployed(
      "Front",
      { app: "front", primary: true, commits: true, members: ["Api", "Leaf", "Front"] },
      { API: "Api", LEAF: "Leaf" },
    );
    const members = {
      ...deployed("Api", { app: "front", primary: false, commits: false }),
      ...deployed("Leaf", { app: undefined, primary: false, commits: false }),
    };
    // Leaf goes; Front and Api stay joined.
    expect(
      await sweep(
        [workerOf("Front"), workerOf("Api")],
        { Front: [declaredBinding("API", "Api")] },
        { ...front, ...members },
      ),
    ).toBeUndefined();
    // The primary Worker goes; Api and Leaf stay joined through Api.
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

  test("refuses Worker.URL on a Worker no root reaches, whose App isn't deployed", async () => {
    const api = resource(worker({}));
    const helper = resource({ Type: "Cloudflare.Worker", id: "Helper", Props: { main: "./h.ts" } });
    const binds = (target: object, name: string) => ({
      sid: name,
      data: {
        bindings: [
          {
            type: "service",
            name,
            service: new Output.PropExpr(Output.of(target as any), "workerName"),
          },
        ],
      },
    });
    expect(
      await sweep(
        [worker({}), { Type: "Cloudflare.Worker", id: "Helper", Props: { main: "./h.ts" } }],
        { Api: [...selfUrl.Api, binds(helper, "Helper")], Helper: [binds(api, "Api")] },
      ),
    ).toContain(
      "Worker Api: `Worker.URL` (PUBLIC_URL) is supported only on a Worker whose App organism deploys",
    );
  });
});

describe("pinnedNameRefusal", () => {
  test("refuses a pin that differs from the Worker's deployed name, naming both and the way out", () => {
    const refusal = pinnedNameRefusal("shop-new", "shop-old");
    expect(refusal).toContain('"shop-old"');
    expect(refusal).toContain('"shop-new"');
    expect(refusal).toContain("keep");
    expect(refusal).toContain("remove the Worker");
  });

  test("allows a pin equal to the deployed name", () => {
    expect(pinnedNameRefusal("shop-old", "shop-old")).toBeUndefined();
  });

  test("allows a pin added to a Worker with no deployed name", () => {
    expect(pinnedNameRefusal("shop-new", undefined)).toBeUndefined();
  });

  test("allows a removed pin", () => {
    expect(pinnedNameRefusal(undefined, "shop-old")).toBeUndefined();
  });

  test("skips a pin that still waits on another resource's output", () => {
    expect(
      pinnedNameRefusal(new Output.PropExpr(Output.of(cache as any), "namespaceId"), "shop-old"),
    ).toBeUndefined();
  });
});

describe("plan warnings for props an Organism ignores", () => {
  /**
   * The plan warnings the sweep logs for a stack of `declared` resources,
   * swept `times` times in one command. Each test names its resources
   * apart, since a warning is logged once per command.
   */
  const warningsOf = async (
    declared: Declared[],
    bindings: Record<string, unknown[]> = {},
    times = 1,
  ) => {
    const warnings: string[] = [];
    const capture = Logger.make(({ logLevel, message }) => {
      if (logLevel === "Warn") {
        warnings.push(([] as unknown[]).concat(message).map(String).join(" "));
      }
    });
    const resources = Object.fromEntries(declared.map(resource).map((r) => [r.FQN, r]));
    await Effect.runPromise(
      Effect.repeat(refuseUnsupported(), { times: times - 1 }).pipe(
        Effect.provide(Logger.layer([capture])),
        Effect.provide(BunServices.layer),
        Effect.provide(inMemoryState({ Test: { unit: {} } })),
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
    return warnings;
  };

  const named = (id: string, Props: Record<string, unknown>): Declared => ({
    Type: "Cloudflare.Worker",
    id,
    Props: { main: "./worker.ts", ...Props },
  });

  test("warns about a D1 database with migrations no Worker binds", async () => {
    const migrations = mkdtempSync(path.join(tmpdir(), "organism-d1-unbound-"));
    try {
      writeFileSync(path.join(migrations, "0001_init.sql"), "SELECT 1;");
      const db = { Type: "Cloudflare.D1Database", id: "Unbound", Props: { migrations } };
      const bound = { Type: "Cloudflare.D1Database", id: "BoundDb", Props: { migrations } };
      const warnings = await warningsOf([named("Binder", {}), db, bound], {
        Binder: [
          {
            sid: "BoundDb",
            data: {
              bindings: [
                {
                  type: "d1",
                  name: "DB",
                  databaseId: new Output.PropExpr(Output.of(resource(bound) as any), "databaseId"),
                },
              ],
            },
          },
        ],
      });
      expect(warnings).toEqual([
        "Organism: D1 database Unbound has `migrations` but no Worker binds it, so nothing applies them; organismd applies a database's migrations when it Commits an App whose Worker binds the database",
      ]);
    } finally {
      rmSync(migrations, { recursive: true, force: true });
    }
  });

  test("warns once for a Worker's Cloudflare-only props, naming each", async () => {
    expect(
      await warningsOf([
        named("Tuned", {
          logpush: true,
          observability: { enabled: true },
          cache: { enabled: true },
          limits: { cpuMs: 50 },
          placement: { mode: "smart" },
          codeUpdateStrategy: { mode: "immediate" },
        }),
      ]),
    ).toEqual([
      "Organism: Worker Tuned sets `logpush`, `observability`, `cache`, `limits`, `placement`, `codeUpdateStrategy`, which have no effect on an Organism",
    ]);
  });

  test("warns for cache and observability settings a Worker's layers contribute", async () => {
    expect(
      await warningsOf([named("Traced", {})], {
        Traced: [
          { sid: "Telemetry", data: { observability: { traces: { enabled: true } } } },
          { sid: "Cache", data: { cache: { enabled: true } } },
        ],
      }),
    ).toEqual([
      "Organism: Worker Traced sets `observability`, `cache`, which have no effect on an Organism",
    ]);
  });

  test("warns for a Durable Object's storage choice, naming its class", async () => {
    expect(
      await warningsOf([named("Stored", {})], {
        Stored: [
          {
            sid: "Ledger",
            data: {
              bindings: [
                {
                  type: "durable_object_namespace",
                  name: "LEDGER",
                  className: "Ledger",
                  storage: "legacy-kv",
                },
              ],
            },
          },
        ],
      }),
    ).toEqual([
      "Organism: Durable Object class Ledger of Worker Stored sets `storage`, which has no effect on an Organism",
    ]);
  });

  test("warns about nothing for a stack setting none of them", async () => {
    expect(
      await warningsOf([named("Plain", { logpush: false }), bucket({ name: "plain-files" })]),
    ).toEqual([]);
  });

  test("warns about a Queue Consumer whose queue no Worker of the stack sends to", async () => {
    const queue = { Type: "Cloudflare.Queues.Queue", id: "Lonely", Props: {} };
    const read = (output: string) => new Output.PropExpr(Output.of(resource(queue) as any), output);
    const consumer = {
      Type: "Cloudflare.Queues.Consumer",
      id: "LonelyConsumer",
      Props: { queueId: read("queueId"), scriptName: "lonely" },
    };
    const declared = [named("LonelyWorker", { name: "lonely" }), queue, consumer];
    expect(
      await warningsOf(declared, {
        LonelyWorker: [
          {
            sid: "Lonely",
            data: { bindings: [{ type: "queue", name: "JOBS", queueName: read("queueName") }] },
          },
        ],
      }),
    ).toEqual([]);
    expect(await warningsOf(declared)).toEqual([
      "Organism: Queue Consumer LonelyConsumer consumes a queue no Worker of this stack sends to; each App keeps its own copy of a queue, so it never receives messages sent from another stack",
    ]);
  });

  test("logs each warning once per command however often the stack is swept", async () => {
    expect(await warningsOf([named("Swept", { limits: { cpuMs: 50 } })], {}, 3)).toEqual([
      "Organism: Worker Swept sets `limits`, which has no effect on an Organism",
    ]);
  });
});

describe("refuseUnsupported for D1 migrations", () => {
  const root = mkdtempSync(path.join(tmpdir(), "organism-d1-"));
  afterAll(() => rmSync(root, { recursive: true, force: true }));
  const dir = (name: string, files: Record<string, string>) => {
    const at = path.join(root, name);
    for (const [file, content] of Object.entries(files)) {
      mkdirSync(path.dirname(path.join(at, file)), { recursive: true });
      writeFileSync(path.join(at, file), content);
    }
    return at;
  };
  const v1 = dir("v1", { "0001_init.sql": "CREATE TABLE a (id INTEGER);" });
  const v1Copy = dir("v1-copy", { "0001_init.sql": "CREATE TABLE a (id INTEGER);" });
  const v2 = dir("v2", { "0001_init.sql": "CREATE TABLE b (id INTEGER);" });
  const database = (id: string, Props: Record<string, unknown>): Declared => ({
    Type: "Cloudflare.D1Database",
    id,
    Props,
  });
  const workerOf = (id: string): Declared => ({
    Type: "Cloudflare.Worker",
    id,
    Props: { main: `./${id}.ts` },
  });
  const binds = (db: Declared, name = "DB") => ({
    sid: db.id,
    data: {
      bindings: [
        {
          type: "d1",
          name,
          databaseId: new Output.PropExpr(Output.of(resource(db) as any), "databaseId"),
        },
      ],
    },
  });
  const helper = resource(workerOf("Helper"));
  const service = {
    sid: "Helper",
    data: {
      bindings: [
        {
          type: "service",
          name: "Helper",
          service: new Output.PropExpr(Output.of(helper as any), "workerName"),
        },
      ],
    },
  };
  /**
   * Api and Helper, joined into one App, binding `apiDb` and `helperDb`.
   */
  const oneApp = (apiDb: Declared, helperDb: Declared, joined = true) =>
    sweep([workerOf("Api"), workerOf("Helper"), apiDb, helperDb], {
      Api: [binds(apiDb), ...(joined ? [service] : [])],
      Helper: [binds(helperDb)],
    });

  test("refuses two Workers of one App giving one database different migrations, naming both", async () => {
    const refusal = await oneApp(
      database("Db", { name: "shared", migrations: v1 }),
      database("Other", { name: "shared", migrations: v2 }),
    );
    expect(refusal).toContain(
      "App of Worker Api: Workers Helper and Api give D1 database shared different migrations",
    );
  });

  test("refuses one Worker binding one database with two different migrations", async () => {
    const db = database("Db", { name: "shared", migrations: v1 });
    const other = database("Other", { name: "shared", migrations: v2 });
    expect(
      await sweep([workerOf("Api"), db, other], { Api: [binds(db), binds(other, "OTHER")] }),
    ).toContain(
      "Worker Api binds D1 database shared through two Database resources with different migrations",
    );
  });

  test("refuses one database tracked in two different tables", async () => {
    expect(
      await oneApp(
        database("Db", { name: "shared", migrations: v1 }),
        database("Other", { name: "shared", migrations: { dir: v1, table: "schema_history" } }),
      ),
    ).toContain("give D1 database shared different migrations");
  });

  test("allows the same migrations, a Worker binding without any, and separate Apps", async () => {
    expect(
      await oneApp(
        database("Db", { name: "shared", migrations: v1 }),
        database("Other", { name: "shared", migrations: v1Copy }),
      ),
    ).toBeUndefined();
    expect(
      await oneApp(
        database("Db", { name: "shared", migrations: v1 }),
        database("Other", { name: "shared" }),
      ),
    ).toBeUndefined();
    expect(
      await oneApp(
        database("Db", { name: "shared", migrations: v1 }),
        database("Other", { name: "shared", migrations: v2 }),
        false,
      ),
    ).toBeUndefined();
    // One resource bound from both Workers gives them its one history.
    const db = database("Db", { migrations: v1 });
    expect(
      await sweep([workerOf("Api"), workerOf("Helper"), db], {
        Api: [binds(db), service],
        Helper: [binds(db)],
      }),
    ).toBeUndefined();
  });

  test("bounds the numeric prefix as organismd does", async () => {
    const largest = dir("largest", { "18446744073709551615_init.sql": "SELECT 1;" });
    expect(await sweep([database("Db", { migrations: largest })])).toBeUndefined();
    const huge = dir("huge", { "18446744073709551616_init.sql": "SELECT 1;" });
    expect(await sweep([database("Db", { migrations: huge })])).toContain(
      'migration "18446744073709551616_init.sql" has a numeric prefix that does not fit',
    );
  });

  test("skips migrations whose directory or table waits on another resource", async () => {
    for (const migrations of [{ dir: pending }, { dir: v1, table: pending }, { out: pending }]) {
      expect(
        await oneApp(
          database("Db", { name: "shared", migrations }),
          database("Other", { name: "shared", migrations: v2 }),
        ),
      ).toBeUndefined();
    }
  });

  test("keeps refusing `importFiles` and `clone`", async () => {
    expect(await sweep([database("Db", { importFiles: ["./seed.sql"] })])).toContain(
      "D1 database Db: `importFiles` is not supported by an Organism",
    );
    expect(await sweep([database("Db", { clone: { name: "other" } })])).toContain(
      "D1 database Db: `clone` is not supported by an Organism",
    );
  });

  test("refuses migrations organismd can't apply", async () => {
    const nested = dir("nested", { "20260101_init/migration.sql": "SELECT 1;" });
    expect(await sweep([database("Db", { migrations: nested })])).toContain(
      "D1 database Db: `migrations`",
    );
    const unnumbered = dir("unnumbered", { "init.sql": "SELECT 1;" });
    expect(await sweep([database("Db", { migrations: unnumbered })])).toContain(
      'migration "init.sql" has no numeric prefix',
    );
    expect(
      await sweep([database("Db", { migrations: { dir: v1, table: "bad-table" } })]),
    ).toContain("`migrations.table`");
    expect(await sweep([database("Db", { migrations: path.join(root, "missing") })])).toContain(
      "D1 database Db: `migrations`",
    );
  });
});
